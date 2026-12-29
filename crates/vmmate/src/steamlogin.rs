//! `steam_login`: sign the dedicated Steam environment's client in with the user's
//! account (`docs/designs/steam.md`, "Login by the agent").
//!
//! The password never passes through an agent, a file, a command line or a log:
//!
//! - It is read only here, at the moment of login, from the macOS login Keychain item
//!   (`KEYCHAIN_SERVICE`, account = the Steam account name) through the Security framework
//!   (`SecItemCopyMatching`). The first read by a new controller build shows macOS's
//!   Keychain prompt; the user approves it. Nothing here routes around that prompt.
//! - It lives in a `Secret` (wiped on drop, no `Display`, `Debug` prints `<redacted>`) and is
//!   turned straight into input records (`inputwire`, also a `Secret`), which go over a pipe
//!   to a fresh in-environment input pump (`helper.exe NUL input`, SendInput; it logs
//!   nothing and its output goes to /dev/null), exactly as the person at the Mac types
//!   through `present`.
//! - The pump, the helper answering the window, process and focus queries this decides on, and
//!   every other helper the controller runs, are started from the **trusted helper tree**
//!   `C:\vmmate\staged\vmmate\` (no guest may write below `staged`, nor rename its ancestors or
//!   `dosdevices/c:`), whose files' sha256 are checked against the controller's builds right
//!   before each spawn (runtime.rs
//!   `stage_trusted`; security review 2026-10-19: `C:\vmmate\helper.exe` is
//!   guest-writable, so an earlier guest run could have replaced it to receive the password).
//!   That makes the helper's files the controller's, not the process: Wine still loads DLLs into
//!   it as the prefix's registry says (HKCU `DllOverrides` and `AppDefaults\helper.exe`), so in
//!   an environment other than the designated one a guest can still put its code into a helper
//!   there (and fake its answers to agents); nothing secret ever reaches those helpers. Only
//!   `steam_login` refuses such overrides first (`guest_env_overrides`, a denylist: see below).
//! - The tool's result, its errors, the run's logs and records never hold it
//!   (`tests::nothing_typed_reaches_the_result_or_errors`). A launch with a Wine `trace` is
//!   refused (a channel such as `+key`/`+msg`/`+server` could print typed characters into
//!   `run_log`).
//!
//! Which environment may receive it (security review 2026-10-19: `egress: "steam"` alone is not
//! enough, any agent can create such an environment and launch its own "Sign in to Steam"
//! window that records keys):
//! - Only the **designated** Steam environment: `vmmate steam-designate <env>` (a CLI step for the
//!   user after setting the environment up; no MCP tool writes it) records it in
//!   `<home>/steam/login-env`, outside every environment.
//! - The designation is **revoked** (the file removed) by every tool call on that environment
//!   except reading ones, `present`, `stop`, `base_snapshot`, `steam_login` and a `launch` of
//!   steam.exe without a trace and with only allowlisted arguments (`STEAM_ARGS`; no `steam://`
//!   URL, no `-applaunch`): `revoke_on_tool`, called by the MCP dispatcher before every tool
//!   call. Any `run` revokes it, steam.exe too. So does any process there that is not Steam's
//!   own, Wine's or vmmate's (a game Steam started, anything a guest started): checked at every
//!   tool call on the environment and again by `steam_login`.
//! - `steam_login` types only into a Steam launched (that way) **after** the designation (its
//!   time is in the file), so every process there started after it.
//! - Designation trusts what happened in the environment before it: whoever designates has set
//!   it up and vouches for it. What a guest could have left behind is checked only where listed
//!   here; the registry scan is a denylist (COM `InprocServer32`, `Drivers32`, Run keys and other
//!   places that load code are not covered: steam.md, "The boundary").
//! - Guest-set tracing is refused: a `WINEDEBUG` or `__CX_UNIX_*` value, or a native override of
//!   any DLL or `AppInit_DLLs`, in the prefix's registry (Wine copies the variables into
//!   child processes' Unix environments), vmmate-nt's tracer (`.vmmate-nttrace`), a Steam
//!   launch with `trace`, and, read live from every process of the environment (KERN_PROCARGS2),
//!   a tracing `WINEDEBUG`, `VMMATE_NT_TRACE*`, a `__CX_UNIX_*` other than the controller's DLL
//!   overrides, or `DYLD_INSERT_LIBRARIES` (`tracing_vars`).
//! - Processes the kernel says started at or before the designation are refused too, and all the
//!   process checks run again, with the designation, right before the password is typed. The
//!   MCP gate runs `steam_login` exclusively (no read of the environment meanwhile). A real login
//!   needs a `dry_run` on the same launch and window first (`dry_runs`).
//! - Exactly one window may carry the sign-in title, owned by the one live steam.exe or a
//!   descendant of it (`procs`, through the trusted helper).
//! - The window is re-read after the click; if the sign-in window was replaced or moved, nothing
//!   is typed. Before each field is typed the trusted helper's `focus` must show the sign-in window
//!   in the foreground with the keyboard focus inside it; otherwise typing stops there (nothing
//!   typed before the account name; the password not typed after it).
//!
//! What remains (steam.md): code already running in the designated environment (Steam itself) sees
//! what is typed there, like on Windows; release builds abort on panic, so a panic would skip the
//! wipe (no code path between reading and typing can panic: buffers are sized up front).

use std::io::Write;
use std::sync::atomic::{Ordering, compiler_fence};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::runtime::Runtime;

#[allow(
    dead_code,
    reason = "the presenter encodes, the pump decodes; this side only encodes"
)]
#[path = "../../vmmate-helper/src/inputwire.rs"]
mod inputwire;
use inputwire::{Input, RECORD};

/// The Keychain item's service name (the account attribute is the Steam account name).
pub const KEYCHAIN_SERVICE: &str = "vmmate-steam";
/// The title of Steam's sign-in window.
pub const SIGNIN_TITLE: &str = "Sign in to Steam";
/// How long `steam_login` waits for the sign-in window to go by default.
const WAIT_DEFAULT_MS: u64 = 20_000;

/// Where the account-name field sits in the sign-in window, as a fraction of its width and
/// height (Steam client 1791918634, 700x440 sign-in window: the field spans x 41-418, y
/// 120-160; this is its middle, clear of the QR code on the right).
const ACCOUNT_FIELD: (f64, f64) = (0.33, 0.32);
/// What `dry_run` types instead of the password (never submitted).
const DRY_RUN_PASSWORD: &str = "vmmate-dry-run";
/// Steam's client, the one program whose launches keep the designation.
pub const STEAM_EXE: &str = "C:\\Program Files (x86)\\Steam\\steam.exe";
/// The arguments a steam.exe `launch` may carry and keep the designation (compared ignoring
/// case, each whole): the headless CEF and CM switches the documented launch uses, and two
/// harmless start-up switches. Anything else (a `steam://` URL, `-applaunch`,
/// `-master_ipc_name_override`, a CEF debugging switch) revokes it.
pub const STEAM_ARGS: &[&str] = &[
    "-cef-disable-gpu",
    "-cef-disable-gpu-compositing",
    "-websocket",
    "-silent",
    "-noverifyfiles",
];
/// Tool calls that leave the designation of the environment they name: they read it, show it
/// to the person at the Mac, stop it or snapshot it. Every other call on it revokes the
/// designation, except a `launch` that `launch_keeps`.
const KEEPS_DESIGNATION: &[&str] = &[
    "windows",
    "frame_stats",
    "wait_window",
    "controls",
    "find",
    "menus",
    "screenshot",
    "get_text",
    "collect_artifacts",
    "run_log",
    "check_imports",
    // reads the program's profile and imports (the menu bar asks on every Open)
    "profile_explain",
    // stops only a runtime install the environment's launch runs (that launch is what the
    // designation is judged on); refused or nothing to stop, it changes nothing
    "runtime_cancel",
    "status",
    "present",
    "stop",
    "base_snapshot",
    "steam_login",
    // Listing and revoking grants never widen what the environment reaches (share_list names no
    // environment; share_revoke only takes access away). Not share_request: with `env` it asks
    // for a mapped folder or a device (microphone, camera, clipboard, controllers) for this
    // environment, so it ends the designation (and steam_login refuses while any is held).
    "share_list",
    "share_revoke",
];
/// Steam's own programs (file names), allowed in the designated environment when they lie in
/// Steam's directory outside `steamapps` (where games are): the client, its CEF helper, and
/// the short-lived driver probes and crash reporter the client starts itself.
const STEAM_PROGRAMS: &[&str] = &[
    "steam.exe",
    "steamwebhelper.exe",
    "gldriverquery.exe",
    "gldriverquery64.exe",
    "vulkandriverquery.exe",
    "vulkandriverquery64.exe",
    "steamerrorreporter.exe",
    "steamerrorreporter64.exe",
];
/// `<home>/steam/login-env`: the designated Steam environment's id and the time of the
/// designation (Unix ms), one per line (controller-owned).
pub fn designation_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join("steam").join("login-env")
}

/// The designated environment and when it was designated (Unix ms), if any. A file without a
/// time (written before 2026-10-19's hardening) designates nothing: designate again.
pub fn designation(home: &std::path::Path) -> Option<(String, u64)> {
    let s = std::fs::read_to_string(designation_path(home)).ok()?;
    let mut lines = s.lines();
    let id = lines.next()?.trim();
    let ms: u64 = lines.next()?.trim().parse().ok()?;
    (!id.is_empty()).then(|| (id.to_string(), ms))
}

/// The designated environment, if any.
pub fn designated(home: &std::path::Path) -> Option<String> {
    designation(home).map(|(id, _)| id)
}

/// End the designation (whatever environment it names). A designation file that cannot be
/// removed is emptied (an empty file designates nothing); either failing is reported on stderr.
fn revoke(home: &std::path::Path) {
    let p = designation_path(home);
    match std::fs::remove_file(&p) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            eprintln!(
                "vmmate: cannot remove the Steam designation {}: {e}",
                p.display()
            );
            if let Err(e) = std::fs::write(&p, b"") {
                eprintln!(
                    "vmmate: cannot empty the Steam designation {} either: {e}",
                    p.display()
                );
            }
        }
    }
}

/// The `steam_login` MCP tool (developer builds only: cargo feature `steam-login`, which
/// package.sh never turns on, so a release catalogue has no such tool).
#[cfg(feature = "steam-login")]
pub fn tool_schema(env: &Value) -> Value {
    let prop = |t: &str, d: &str| json!({"type": t, "description": d});
    json!({
        "name": "steam_login",
        "description": "Sign the Steam client in with the configured Steam account, only in the dedicated Steam environment (env_create egress \"steam\"), with steam.exe launched headless (no trace) and its \"Sign in to Steam\" window up. The controller reads the password from the Mac's login Keychain (item vmmate-steam) at this moment and types it into Steam's window; the agent never sees it and it is never logged or returned. The first use by a controller build shows macOS's Keychain prompt (approve it when prompted). Only in the designated environment (`vmmate steam-designate <env>`, an operator CLI step, then launch steam.exe: a Steam launched before the designation is refused). Every call on that environment except reading ones, present, stop, base_snapshot and a launch of steam.exe with only -cef-disable-gpu, -cef-disable-gpu-compositing, -websocket, -silent or -noverifyfiles revokes it (any run does, also of steam.exe), and so does any game or other program running there. A real sign-in needs a dry_run on the same Steam launch and window first (check its screenshot: account name in the first field, dots in the second). Returns signed_in; false with typed true means the window is still up: usually Steam Guard (a code emailed to the account owner: call present so the user can type it; or an approval in the Steam Mobile App), or a refused sign-in.",
        "inputSchema": {
            "type": "object",
            "properties": {"env": env, "account": prop("string", "The Steam account name (= the Keychain item's account)"), "wait_ms": prop("integer", "How long to wait for the sign-in window to go (default 20000, at most 120000)"), "dry_run": prop("boolean", "Check the window and the typing path without signing in: no Keychain read, types the account name and a placeholder, never presses Enter (default false)")},
            "required": ["env", "account"],
            "additionalProperties": false,
        },
    })
}

/// `vmmate steam-designate <env>`: make `id` (an `egress: "steam"` environment) the one
/// `steam_login` may type into, from now on: only a Steam launched after this counts.
/// Replaces any earlier designation.
pub fn designate(rt: &Runtime, id: &str) -> Result<Value> {
    let meta = rt.meta(id)?;
    if meta.egress.as_deref() != Some("steam") {
        return Err(Error::PolicyViolation(format!(
            "{id} is not a Steam environment (env_create with egress \"steam\")"
        )));
    }
    let p = designation_path(rt.home());
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::io_path("create", dir, e))?;
    }
    let ms = crate::run::now_ms();
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, format!("{id}\n{ms}\n")).map_err(|e| Error::io_path("write", &tmp, e))?;
    std::fs::rename(&tmp, &p).map_err(|e| Error::io_path("rename", &p, e))?;
    Ok(json!({"designated": id, "file": p, "since_ms": ms,
        "next": "launch steam.exe now (a Steam launched before this designation is not typed into)"}))
}

/// Whether a `launch` of `exe` with `args`, `trace` and its other options keeps the designation:
/// steam.exe, no Wine trace, only `STEAM_ARGS`, and `plain` options (Wine's Direct3D 11 and 9,
/// no HUD: `d3d11`/`d3d9: "vmmate"` make Steam's processes load native d3d11/dxgi/d3d9 DLLs
/// from the guest-writable system32, the HUD loads its own).
pub fn launch_keeps(exe: &str, args: &[String], trace: Option<&str>, plain: bool) -> bool {
    exe.eq_ignore_ascii_case(STEAM_EXE)
        && trace.is_none()
        && plain
        && args
            .iter()
            .all(|a| STEAM_ARGS.iter().any(|ok| a.eq_ignore_ascii_case(ok)))
}

/// Whether tool `name` with arguments `a` ends the designation of the environment it names:
/// everything but `KEEPS_DESIGNATION` and a `launch` that `launch_keeps` (any `run` does,
/// steam.exe's too: it may join the live Steam's server with other arguments).
pub fn revokes(name: &str, a: &Value) -> bool {
    if name == "launch" {
        let exe = a.get("exe").and_then(Value::as_str).unwrap_or("");
        let args: Option<Vec<String>> = match a.get("args") {
            None | Some(Value::Null) => Some(Vec::new()),
            Some(Value::Array(v)) => v.iter().map(|x| x.as_str().map(str::to_string)).collect(),
            Some(_) => None,
        };
        let trace = match a.get("trace") {
            None | Some(Value::Null) => None,
            Some(t) => Some(t.as_str().unwrap_or("?")),
        };
        let wine = |k: &str| match a.get(k) {
            None | Some(Value::Null) => true,
            Some(v) => v.as_str() == Some("wine"),
        };
        let no_hud = matches!(
            a.get("hud"),
            None | Some(Value::Null) | Some(Value::Bool(false))
        );
        let d3d12_default = match a.get("d3d12") {
            None | Some(Value::Null) => true,
            Some(v) => v.as_str() == Some("none"),
        };
        // an unnamed d3d11 is the launch default for this exe (Wine's for steam.exe, vmmate's
        // for anything else, which launch_keeps refuses anyway)
        let d3d11_wine = match a.get("d3d11") {
            None | Some(Value::Null) => {
                crate::runtime::D3d11::default_for(Some(exe), false) == crate::runtime::D3d11::Wine
            }
            Some(v) => v.as_str() == Some("wine"),
        };
        // the unnamed d3d9 resolves the same way
        let d3d9_wine = match a.get("d3d9") {
            None | Some(Value::Null) => {
                crate::runtime::D3d9::default_in(
                    crate::runtime::D3dDefault::from_env(),
                    Some(exe),
                    false,
                ) == crate::runtime::D3d9::Wine
            }
            Some(_) => wine("d3d9"),
        };
        let plain = d3d11_wine && d3d9_wine && d3d12_default && no_hud;
        return !args.is_some_and(|args| launch_keeps(exe, &args, trace, plain));
    }
    !KEEPS_DESIGNATION.contains(&name)
}

/// Called before every MCP tool call on an environment: a call that `revokes` on the designated
/// environment removes the designation before it runs, and so does a process there that is not
/// Steam's, Wine's or vmmate's own (`foreign_processes`: a game Steam started, or anything else).
pub fn revoke_on_tool(rt: &Runtime, name: &str, a: &Value) {
    let Some(env) = a.get("env").and_then(Value::as_str) else {
        return;
    };
    if designated(rt.home()).as_deref() != Some(env) {
        return;
    }
    if revokes(name, a) || !foreign_processes(rt, env).is_empty() {
        revoke(rt.home());
    }
}

/// Whether a Windows image path is one the designated environment may run: Wine's background
/// programs in system32/syswow64, vmmate's trusted helper copies (the controller runs no other
/// helper: a `C:\vmmate\helper.exe` process is a guest's), and Steam's own programs in its
/// directory outside `steamapps`.
pub fn allowed_image(path: &str) -> bool {
    let p = path.to_ascii_lowercase().replace('/', "\\");
    if p.split('\\').any(|c| c == ".." || c == ".") {
        return false;
    }
    let (dir, base) = p.rsplit_once('\\').unwrap_or(("", p.as_str()));
    if (dir == "c:\\windows\\system32" || dir == "c:\\windows\\syswow64")
        && crate::run::WINE_SERVICES.contains(&base)
    {
        return true;
    }
    if crate::run::is_trusted_helper(&p) {
        return true;
    }
    let steam_dir = "c:\\program files (x86)\\steam";
    (dir == steam_dir || dir.starts_with(&format!("{steam_dir}\\")))
        && !dir.contains("\\steamapps")
        && STEAM_PROGRAMS.contains(&base)
}

/// Whether an argv[0] is a Windows path (`X:\...`), as Wine sets it for its processes.
fn windows_path(argv0: &str) -> bool {
    let b = argv0.as_bytes();
    b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// The directory of this binary: vmmate's own programs (the environment host, the presenter).
fn own_dir() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
}

/// The processes of environment `id` (`Runtime::env_pids`) that the designated environment may
/// not have: a Windows program other than `allowed_image`, or a Unix program that is neither the
/// engine's nor vmmate's own. By argv[0], which the process could change: this finds what Steam
/// starts and what a guest left behind; `steam_login` adds the start times (`older_than`).
pub fn foreign_processes(rt: &Runtime, id: &str) -> Vec<String> {
    let own = own_dir();
    let mut out = Vec::new();
    for pid in rt.env_pids(id).unwrap_or_default() {
        let exe = crate::run::process_exe(pid);
        let Some(argv0) = crate::run::process_argv0(pid) else {
            if crate::run::pid_exists(pid) {
                out.push(format!("pid {pid} (arguments unreadable)"));
            }
            continue;
        };
        let ok = if windows_path(&argv0) {
            allowed_image(&argv0)
        } else {
            exe.as_deref().is_some_and(|e| {
                rt.engine_owns(e) || own.as_deref().is_some_and(|d| e.starts_with(d))
            }) || crate::warm::is_spare_loader(pid)
        };
        if !ok && crate::run::pid_exists(pid) {
            out.push(format!("pid {pid} {argv0}"));
        }
    }
    out
}

/// The processes among `pids` the kernel says started at or before `since_ms` (Unix ms), other
/// than vmmate's own programs (`own_dir`: the environment host may outlive launches). A process
/// cannot change its start time, so this finds anything left from before the designation,
/// whatever it calls itself; a process whose start cannot be read counts.
pub fn older_than(pids: &[i32], since_ms: u64) -> Vec<String> {
    let own = own_dir();
    let mut out = Vec::new();
    for &pid in pids {
        if crate::run::process_exe(pid)
            .zip(own.as_deref())
            .is_some_and(|(e, d)| e.starts_with(d))
        {
            continue;
        }
        match crate::run::process_start(pid) {
            Some((s, us)) if s * 1000 + us / 1000 > since_ms => {}
            Some(_) => out.push(format!("pid {pid}")),
            None if crate::run::pid_exists(pid) => {
                out.push(format!("pid {pid} (start unreadable)"))
            }
            None => {}
        }
    }
    out
}

/// The tracing variables (`tracing_var`) in a KERN_PROCARGS2 block, by name: every string after
/// the executable path that looks like `NAME=value` (argv included: a rewritten argument area
/// cannot hide the environment's start; a false refusal is the price), and a wineserver started
/// with `-d`/`--debug` (its request log shows injected keys).
pub fn tracing_vars(block: &[u8]) -> Vec<String> {
    let Some(argc) = block
        .get(..4)
        .and_then(|b| b.try_into().ok())
        .map(i32::from_ne_bytes)
    else {
        return vec!["(no argument block)".into()];
    };
    let rest = &block[4..];
    let Some(path_end) = rest.iter().position(|&b| b == 0) else {
        return vec![];
    };
    let exec_path = String::from_utf8_lossy(&rest[..path_end]).into_owned();
    let mut found = Vec::new();
    let strings: Vec<&[u8]> = rest[path_end..]
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .collect();
    let wineserver = |p: &str| p.rsplit('/').next() == Some("wineserver");
    let argv = &strings[..(argc.max(0) as usize).min(strings.len())];
    let argv0 = argv
        .first()
        .map(|a| String::from_utf8_lossy(a).into_owned());
    if (wineserver(&exec_path) || argv0.as_deref().is_some_and(wineserver))
        && argv.iter().skip(1).any(|a| {
            let a = String::from_utf8_lossy(a);
            a.starts_with("-d") || a.starts_with("--debug")
        })
    {
        found.push("wineserver -d".to_string());
    }
    for s in strings {
        let s = String::from_utf8_lossy(s);
        let Some((k, v)) = s.split_once('=') else {
            continue;
        };
        if tracing_var(k, v) && !found.iter().any(|f| f == k) {
            found.push(k.to_string());
        }
    }
    found
}

/// Whether a load order (`n,b`, `native`, `b`, ...) asks for a native DLL: a piece of it, split
/// at `,`, space or tab, starts with `n` (docs/specs/registry-text-scan.md REG-33, observed with
/// docs/specs/probes/ordprobe: `x n` and `b n` ask for one, `bn` does not).
fn native_order(order: &str) -> bool {
    order
        .split([',', ' ', '\t'])
        .any(|t| t.starts_with(['n', 'N']))
}

/// Whether a `WINEDLLOVERRIDES` value (`a,b=order;c=order`) asks for any native DLL (REG-34).
fn native_overrides(value: &str) -> bool {
    value
        .split(';')
        .filter_map(|e| e.split_once('='))
        .any(|(_, order)| native_order(order))
}

/// A variable that makes an engine process trace, or loads code into it: `WINEDEBUG` other than
/// the controller's (`-all`, optionally `err+all`/`fixme-all`), vmmate-nt's tracer
/// (`VMMATE_NT_TRACE*`), DLL overrides asking for a native DLL (`WINEDLLOVERRIDES`, and its
/// CodeWeavers promotion `__CX_UNIX_WINEDLLOVERRIDES`, which vmmate's desktop and service host
/// use for builtins only), any other `__CX_UNIX_*`, another DLL search path or server
/// (`WINEDLLPATH`, `WINESERVER`), and any `DYLD_*`.
///
/// Names compare case-sensitively, as the Unix environment does (the kernel's lowercase `apple`
/// strings such as `dyld_file=` after the environment are no variables); the registry scan
/// passes its names uppercased.
pub fn tracing_var(name: &str, value: &str) -> bool {
    let n = name;
    match n {
        "WINEDEBUG" => !value.split(',').all(|i| {
            let i = i.trim().to_ascii_lowercase();
            matches!(
                i.as_str(),
                "" | "-all" | "err+all" | "fixme-all" | "-fixme" | "warn-all" | "-warn"
            )
        }),
        "WINEDLLOVERRIDES" | "__CX_UNIX_WINEDLLOVERRIDES" => native_overrides(value),
        "WINEDLLPATH" | "WINESERVER" => true,
        _ => {
            n.starts_with("VMMATE_NT_TRACE")
                || n.starts_with("__CX_UNIX_")
                || n.starts_with("DYLD_")
        }
    }
}

/// The processes among `pids` whose live environment traces (`tracing_vars`), as "pid N: NAMES".
/// KERN_PROCARGS2 shows the environment a process started with, so a Steam started traced
/// is found even after the registry value that did it was removed. A process that is there but
/// whose block cannot be read counts (fail closed).
pub fn live_tracing(pids: &[i32]) -> Vec<String> {
    let mut out = Vec::new();
    for &pid in pids {
        match crate::run::procargs_block(pid) {
            Some(b) => {
                let v = tracing_vars(&b);
                if !v.is_empty() {
                    out.push(format!("pid {pid}: {}", v.join(", ")));
                }
            }
            None if crate::run::pid_exists(pid) => {
                out.push(format!("pid {pid}: environment unreadable"));
            }
            None => {}
        }
    }
    out
}

// The scan of the prefix's registry files: crate vmmate-regscan, an implementation of
// docs/specs/registry-text-scan.md; here only the files, the system folders and the
// controller's predicates.

/// Names read of each system folder at most; a folder with more counts as unlistable, and every
/// name as a system program (fail closed).
const MAX_SYSTEM_NAMES: usize = 100_000;

/// Whether `exe` (lower case) is Steam's own or vmmate's program: its `AppDefaults` choices
/// count against the designation (docs/specs/registry-text-scan.md, REG-32).
pub(crate) fn not_a_game(exe: &str) -> bool {
    STEAM_PROGRAMS.contains(&exe) || vmmate_regscan::NOT_GAMES.contains(&exe)
}

/// The lower-case file names in the prefix's system32 and syswow64; `None`: a folder that
/// exists could not be listed without following a link, or holds more than `MAX_SYSTEM_NAMES`
/// names (docs/specs/registry-text-scan.md section 5).
pub(crate) fn system_program_names(
    prefix: &std::path::Path,
) -> Option<std::collections::HashSet<String>> {
    let mut names = std::collections::HashSet::new();
    for sub in ["drive_c/windows/system32", "drive_c/windows/syswow64"] {
        let dir = prefix.join(sub);
        match crate::guestfs::stat_at(prefix, &dir) {
            Ok(None) => continue,
            Ok(Some(_)) => {}
            Err(_) => return None,
        }
        let fd = crate::guestfs::open_dir(prefix, &dir).ok()?;
        let list = crate::guestfs::list_at_max(&fd, &dir, MAX_SYSTEM_NAMES + 1).ok()?;
        if list.len() > MAX_SYSTEM_NAMES {
            return None;
        }
        names.extend(
            list.iter()
                .map(|n| String::from_utf8_lossy(n.to_bytes()).to_lowercase()),
        );
    }
    Some(names)
}

/// The guest overrides found in the prefix's registry files, no duplicates, in the order found;
/// empty: none (docs/specs/registry-text-scan.md sections 1, 3 and 5). `own_ok` says whether a
/// program named in vmmate's service profiles is the controller's build in that prefix;
/// `appdefaults` is the controller's record of the `AppDefaults` choices vmmate wrote.
pub fn guest_env_overrides(
    prefix: &std::path::Path,
    own_ok: &dyn Fn(&str) -> bool,
    appdefaults: &crate::appdefaults::Choices,
) -> Vec<String> {
    guest_env_overrides_with(
        prefix,
        own_ok,
        crate::profile::profiles_enabled(),
        appdefaults,
    )
}

/// [`guest_env_overrides`] with the profiles switch (`VMMATE_PROFILES`) as a parameter.
fn guest_env_overrides_with(
    prefix: &std::path::Path,
    own_ok: &dyn Fn(&str) -> bool,
    profiles_on: bool,
    appdefaults: &crate::appdefaults::Choices,
) -> Vec<String> {
    // the system folders are listed once, and only when a choice vmmate wrote is found (REG-32)
    let system = std::cell::OnceCell::new();
    let choice = |exe: &str, dll: &str, data: &str| {
        crate::appdefaults::wrote(appdefaults, exe, dll, data)
            && vmmate_regscan::is_game(
                exe,
                STEAM_PROGRAMS,
                system.get_or_init(|| system_program_names(prefix)).as_ref(),
            )
    };
    let policy = vmmate_regscan::Policy {
        tracing_var: &tracing_var,
        native_order: &native_order,
        own_ok,
        game_choice: profiles_on.then_some(&choice as vmmate_regscan::GameChoice),
    };
    let mut out = vmmate_regscan::Findings::new();
    for (file, user) in [("user.reg", true), ("system.reg", false)] {
        let path = prefix.join(file);
        // a missing file is skipped (REG-20); anything else that cannot be read counts (REG-21)
        if matches!(crate::guestfs::stat_at(prefix, &path), Ok(None)) {
            continue;
        }
        match crate::guestfs::read_capped(prefix, &path, vmmate_regscan::MAX_FILE) {
            Ok(b) => vmmate_regscan::scan(file, user, &b, &policy, &mut out),
            Err(crate::error::Error::DiskQuota(_)) => {
                out.push(format!("{file} (unscannable: larger than 64 MiB)"));
            }
            Err(e) => {
                out.push(format!("{file} (unreadable: {e})"));
            }
        }
    }
    out.into_vec()
}

/// Overwrite bytes so the compiler cannot drop the stores.
pub fn wipe(b: &mut [u8]) {
    for x in b.iter_mut() {
        // SAFETY: a valid, aligned, exclusive reference.
        unsafe { std::ptr::write_volatile(x, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Secret bytes: wiped (whole capacity) when dropped, never printed.
pub struct Secret(Vec<u8>);

impl Secret {
    /// An empty buffer that never reallocates below `cap` (a reallocation would leave a
    /// copy behind unwiped).
    pub fn with_capacity(cap: usize) -> Self {
        Secret(Vec::with_capacity(cap))
    }
    /// Append; panics rather than reallocating (callers size the buffer first).
    fn push(&mut self, bytes: &[u8]) {
        assert!(
            self.0.len() + bytes.len() <= self.0.capacity(),
            "secret buffer sized too small"
        );
        self.0.extend_from_slice(bytes);
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Secret {
    /// Zero the whole capacity and empty the buffer (also what dropping does).
    fn wipe_all(&mut self) {
        let cap = self.0.capacity();
        // SAFETY: the Vec owns `cap` bytes; u8 has no invalid values and no drop glue.
        unsafe {
            let p = self.0.as_mut_ptr();
            for i in 0..cap {
                std::ptr::write_volatile(p.add(i), 0);
            }
            self.0.set_len(0);
        }
        compiler_fence(Ordering::SeqCst);
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.wipe_all();
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// A Steam account name: letters, digits and underscore, 3-64 characters (what Steam
/// accepts; also keeps the Keychain query and the result plain).
pub fn valid_account(a: &str) -> bool {
    (3..=64).contains(&a.len()) && a.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The records that sign in: click the account-name field at `field` (screen pixels),
/// select all (Ctrl+A, replacing a remembered name), type `account`, Tab, select all
/// (replacing anything typed there before), type the password, and with `submit` Enter. The first `RECORD * 2` bytes are the click; the rest
/// the typing.
pub fn login_records(
    field: (i32, i32),
    account: &str,
    password: &Secret,
    submit: bool,
) -> Result<Secret> {
    let pw = std::str::from_utf8(password.as_bytes()).map_err(|_| {
        Error::InvalidArgument(format!(
            "the Keychain item {KEYCHAIN_SERVICE} does not hold UTF-8 text"
        ))
    })?;
    if pw.is_empty() {
        return Err(Error::InvalidArgument(format!(
            "the Keychain item {KEYCHAIN_SERVICE} is empty"
        )));
    }
    let pw_units: usize = pw.chars().map(char::len_utf16).sum();
    let acct_units = account.encode_utf16().count();
    // click (2) + ctrl+A (4) + account + tab (2) + ctrl+A (4) + password + enter (2)
    let n = 2 + 4 + acct_units + 2 + 4 + pw_units + 2;
    let mut out = Secret::with_capacity(n * RECORD);
    let (x, y) = field;
    let key = |vk: u16, down: bool| Input::Key {
        vk,
        down,
        extended: false,
    };
    for r in [
        Input::Button {
            x,
            y,
            button: 0,
            down: true,
        },
        Input::Button {
            x,
            y,
            button: 0,
            down: false,
        },
        key(0x11, true), // VK_CONTROL
        key(0x41, true), // 'A'
        key(0x41, false),
        key(0x11, false),
    ] {
        out.push(&r.encode());
    }
    for unit in account.encode_utf16() {
        out.push(&Input::Char { unit }.encode());
    }
    out.push(&key(0x09, true).encode()); // VK_TAB
    out.push(&key(0x09, false).encode());
    for r in [
        key(0x11, true),
        key(0x41, true),
        key(0x41, false),
        key(0x11, false),
    ] {
        out.push(&r.encode());
    }
    let mut buf = [0u16; 2];
    for c in pw.chars() {
        for &unit in c.encode_utf16(&mut buf).iter() {
            let mut rec = Input::Char { unit }.encode();
            out.push(&rec);
            wipe(&mut rec);
        }
    }
    // SAFETY: plain u16 storage, viewed as bytes to wipe it.
    wipe(unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), 4) });
    if submit {
        out.push(&key(0x0D, true).encode()); // VK_RETURN
        out.push(&key(0x0D, false).encode());
    }
    Ok(out)
}

/// The screen point of the account-name field in a window with `rect` [l, t, r, b].
pub fn account_field(rect: [i64; 4]) -> (i32, i32) {
    let [l, t, r, b] = rect;
    let x = l as f64 + (r - l) as f64 * ACCOUNT_FIELD.0;
    let y = t as f64 + (b - t) as f64 * ACCOUNT_FIELD.1;
    (x.round() as i32, y.round() as i32)
}

/// What grant environment `id` holds, if any: a mapped Mac folder, or a device (microphone,
/// camera, clipboard, game controllers). A store that cannot be read counts as holding one
/// (fail closed).
fn grants_held(home: &std::path::Path, id: &str) -> Option<String> {
    let st = crate::grants::Store::new(home);
    match crate::mapped::all(&st) {
        Ok(g) if g.iter().any(|g| g.env == id) => return Some("a mapped folder".into()),
        Ok(_) => {}
        Err(_) => return Some("grants that cannot be read (mapped-grants.json)".into()),
    }
    match st.devices() {
        Ok(d) => d
            .iter()
            .find(|d| d.env == id)
            .map(|d| format!("a {} grant", d.kind)),
        Err(_) => Some("grants that cannot be read (device-grants.json)".into()),
    }
}

/// Sign the Steam client of environment `id` in as `account` (see the module comment).
/// `wait_ms`: how long to wait for the sign-in window to go (0: do not wait). `dry_run`:
/// no Keychain read and no Enter; types `account` and a placeholder into the fields, to
/// check the window geometry and the typing path (clear the fields before a real login).
pub fn steam_login(
    rt: &Runtime,
    id: &str,
    account: &str,
    wait_ms: Option<u64>,
    dry_run: bool,
) -> Result<Value> {
    let meta = rt.meta(id)?;
    if meta.egress.as_deref() != Some("steam") {
        return Err(Error::PolicyViolation(format!(
            "steam_login works only in the dedicated Steam environment (env_create with egress \"steam\"); {id} is not one"
        )));
    }
    if !valid_account(account) {
        return Err(Error::InvalidArgument(
            "account: a Steam account name (letters, digits, underscore; 3-64)".into(),
        ));
    }
    if let Some(held) = grants_held(rt.home(), id) {
        return Err(Error::PolicyViolation(format!(
            "steam_login refuses an environment that holds {held} (a shared Mac folder or device \
             reaches into the Steam session): revoke it first (share_list, share_revoke)"
        )));
    }
    let since = preflight(rt, id, &meta.dir)?;
    let mut th = rt.trusted_helper(id)?;
    let (procs, steam_pid) = environment_checks(rt, id, since, &mut th)?;
    let wins = th.json(&["windows"])?;
    let list = wins.as_array().cloned().unwrap_or_default();
    let title = |w: &Value| w["title"].as_str().unwrap_or("").to_string();
    let signin = match signin_window(&list) {
        Ok(Some(w)) => w,
        Ok(None) => {
            let titles: Vec<String> = list.iter().map(title).collect();
            if titles.iter().any(|t| t == "Steam") {
                return Ok(
                    json!({"env": id, "signed_in": true, "typed": false, "note": "no sign-in window: Steam is already signed in"}),
                );
            }
            return Err(Error::NotFound(format!(
                "no {SIGNIN_TITLE:?} window yet (visible: {titles:?}); wait_window for it and retry"
            )));
        }
        Err(n) => {
            return Err(Error::PolicyViolation(format!(
                "{n} windows are titled {SIGNIN_TITLE:?} in {id} (exactly one is typed into): nothing was typed"
            )));
        }
    };
    let owner = signin["pid"].as_u64().unwrap_or(0);
    if !descends_from(&procs, owner, steam_pid) {
        return Err(Error::PolicyViolation(format!(
            "the {SIGNIN_TITLE:?} window belongs to process {owner}, not to the live steam.exe ({steam_pid}) or a process it started: nothing was typed"
        )));
    }
    let rect: Vec<i64> = signin["rect"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let rect: [i64; 4] = rect
        .try_into()
        .map_err(|_| Error::HelperFailed("sign-in window without a rect".into()))?;
    let field = account_field(rect);
    let hwnd = signin["hwnd"].clone();
    let hwnd_s = hwnd
        .as_i64()
        .map(|h| h.to_string())
        .ok_or_else(|| Error::HelperFailed("sign-in window without a handle".into()))?;
    // A real login only after a dry run on this same launch and window placement, whose
    // screenshot showed the account name in the first field and dots in the second: the click
    // and Tab are by position, and a password in a visible field would show in screenshots.
    let live_started = rt.live_launch(id).map(|l| l.started_ms).unwrap_or(0);
    if !dry_run && dry_runs().get(id) != Some(&(live_started, signin["rect"].clone())) {
        return Err(Error::InvalidArgument(
            "call steam_login with dry_run true first for this Steam launch and window, and check its screenshot (account name in the first field, dots in the second), then call it without dry_run".into(),
        ));
    }
    // The person's input through `present` must not interleave with the login's keys.
    let presenter_stopped = crate::present::stop_if_running(id);

    // The password exists from here to the end of `type_records`.
    let records = if dry_run {
        let mut p = Secret::with_capacity(DRY_RUN_PASSWORD.len());
        p.push(DRY_RUN_PASSWORD.as_bytes());
        login_records(field, account, &p, false)?
    } else {
        let password = keychain::password(KEYCHAIN_SERVICE, account)?;
        login_records(field, account, &password, true)?
    };
    // Each field is typed only if the sign-in window is still the same one, at the same place,
    // in the foreground with the keyboard focus inside it (asked of the trusted helper).
    let th = std::cell::RefCell::new(th);
    let ready = |i: usize| {
        let mut th = th.borrow_mut();
        // before the password: the designation and every process check again (a call that
        // ran meanwhile, or something Steam started)
        if i == 2
            && (designation(rt.home()).is_none_or(|(d, ms)| d != id || ms != since)
                || environment_checks(rt, id, since, &mut th).is_err())
        {
            return false;
        }
        let same = th
            .json(&["windows"])
            .ok()
            .and_then(|w| w.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .any(|w| w["hwnd"] == hwnd && w["rect"] == signin["rect"] && title(w) == SIGNIN_TITLE);
        same && th
            .json(&["focus", &hwnd_s])
            .is_ok_and(|f| focus_ok(&f, &hwnd))
    };
    let sent = type_records(rt, id, &records, segment_ends(account), ready)?;
    drop(records);
    match sent {
        Typed::All => {}
        Typed::Nothing => {
            return Err(Error::AppUnresponsive(
                "the sign-in window changed after the click (replaced, moved, or not in the foreground with the focus in it): nothing was typed; call steam_login again".into(),
            ));
        }
        Typed::AccountOnly => {
            return Err(Error::AppUnresponsive(
                "the sign-in window lost the foreground or the focus after the account name was typed: the password was not typed; call steam_login again".into(),
            ));
        }
    }
    let mut th = th.into_inner();
    if dry_run {
        dry_runs().insert(id.to_string(), (live_started, signin["rect"].clone()));
        return Ok(
            json!({"env": id, "dry_run": true, "typed": true, "signed_in": false,
            "field": [field.0, field.1], "presenter_stopped": presenter_stopped,
            "next": "screenshot the sign-in window: the account name should be in the first field and the password field should show dots; nothing was submitted"}),
        );
    }

    let limit = wait_ms.unwrap_or(WAIT_DEFAULT_MS).min(120_000);
    let t0 = Instant::now();
    loop {
        let titles: Vec<String> = th
            .json(&["windows"])
            .ok()
            .and_then(|w| w.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .map(title)
            .collect();
        let up = titles.iter().any(|t| t == SIGNIN_TITLE);
        if !up && titles.iter().any(|t| t.starts_with("Steam")) {
            return Ok(json!({"env": id, "signed_in": true, "typed": true,
                "presenter_stopped": presenter_stopped,
                "waited_ms": t0.elapsed().as_millis() as u64}));
        }
        if t0.elapsed().as_millis() as u64 >= limit {
            return Ok(json!({"env": id, "signed_in": false, "typed": true,
                "presenter_stopped": presenter_stopped,
                "waited_ms": t0.elapsed().as_millis() as u64,
                "next": "the sign-in window is still up: usually Steam Guard (a code Steam emailed to the account owner, or an approval in the Steam Mobile App), or the sign-in was refused. Take a screenshot to see which; for a code, call `present` so the user can type it; call steam_login again only after a refusal or a timeout back to the sign-in page"}));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The checks before anything is read from the Keychain or typed, from what the controller
/// knows and the prefix's files: the designation, guest-set tracing in the registry,
/// vmmate-nt's tracer, and the live launch (a Steam launch that keeps the designation,
/// untraced, started after the designation).
fn preflight(rt: &Runtime, id: &str, prefix: &std::path::Path) -> Result<u64> {
    let since = match designation(rt.home()) {
        Some((d, ms)) if d == id => ms,
        _ => {
            return Err(Error::PolicyViolation(format!(
                "{id} is not the designated Steam environment (none is, or something other than Steam ran in it since): run `vmmate steam-designate {id}` after setting it up, then launch Steam"
            )));
        }
    };
    let appdefaults = crate::profile::appdefaults_state(rt.home(), id)
        .map(|p| crate::appdefaults::state_of(&p))
        .unwrap_or_default();
    let overrides = guest_env_overrides(prefix, &|exe| rt.own_program_ok(id, exe), &appdefaults);
    if !overrides.is_empty() {
        return Err(Error::PolicyViolation(format!(
            "the environment's registry sets {overrides:?}, which Wine passes into Steam's processes (tracing, or a guest DLL): remove them and relaunch Steam"
        )));
    }
    // vmmate-nt's system-call tracer (docs/designs/vmmate-nt.md) records call arguments of
    // every process: never next to a login.
    if std::fs::symlink_metadata(prefix.join(".vmmate-nttrace")).is_ok() {
        return Err(Error::PolicyViolation(
            "this environment has vmmate-nt's tracer on (.vmmate-nttrace in its prefix): remove it and relaunch Steam first".into(),
        ));
    }
    live_verdict(rt.live_launch(id), since, id)?;
    Ok(since)
}

type DryRuns = std::collections::HashMap<String, (u64, Value)>;

/// Dry runs that typed into a sign-in window: environment -> (the live launch's start, the
/// window's rect). A real login needs one for its own launch and window.
fn dry_runs() -> std::sync::MutexGuard<'static, DryRuns> {
    static M: std::sync::OnceLock<std::sync::Mutex<DryRuns>> = std::sync::OnceLock::new();
    M.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The checks of the environment's processes, before anything is typed and again before the
/// password: none started at or before the designation (`older_than`, kernel start times), none
/// with tracing or injected code in its environment (`live_tracing`), none foreign by its name
/// (`foreign_processes`), and the trusted helper's `procs` (`check_procs`). A foreign process
/// revokes the designation. Returns the `procs` list and the live steam.exe's Windows pid.
fn environment_checks(
    rt: &Runtime,
    id: &str,
    since: u64,
    th: &mut crate::runtime::TrustedHelper<'_>,
) -> Result<(Value, u64)> {
    let pids = rt.env_pids(id)?;
    let old = older_than(&pids, since);
    if !old.is_empty() {
        return Err(Error::PolicyViolation(format!(
            "processes of {id} started before its designation ({old:?}): stop the environment and launch Steam again"
        )));
    }
    let traced = live_tracing(&pids);
    if !traced.is_empty() {
        return Err(Error::PolicyViolation(format!(
            "processes of {id} run with tracing or injected code in their environment ({traced:?}): stop the environment, remove what set it, relaunch Steam"
        )));
    }
    let foreign = foreign_processes(rt, id);
    if !foreign.is_empty() {
        revoke(rt.home());
        return Err(Error::PolicyViolation(format!(
            "{id} runs programs other than Steam's, Wine's and VMMate's ({foreign:?}): the designation is revoked; stop the environment, designate it again, relaunch Steam"
        )));
    }
    let procs = th.json(&["procs"])?;
    match check_procs(&procs) {
        Ok(p) => Ok((procs, p)),
        Err(ProcsVerdict::Foreign(f)) => {
            revoke(rt.home());
            Err(Error::PolicyViolation(format!(
                "{id} runs programs other than Steam's, Wine's and VMMate's ({f:?}): the designation is revoked; stop the environment, designate it again, relaunch Steam"
            )))
        }
        Err(ProcsVerdict::Steam(n)) => Err(Error::PolicyViolation(format!(
            "{n} steam.exe processes run in {id} (exactly one is typed into): stop the environment and relaunch Steam"
        ))),
    }
}

/// `preflight`'s verdict on the environment's live launch, given the designation time.
fn live_verdict(
    live: Option<crate::runtime::LiveLaunch>,
    designated_ms: u64,
    id: &str,
) -> Result<()> {
    let Some(live) = live else {
        return Err(Error::InvalidArgument(format!(
            "Steam is not running in {id}: launch steam.exe first (headless display)"
        )));
    };
    if live.traced {
        return Err(Error::PolicyViolation(
            "the running Steam was launched with a Wine trace, which could record typed keys in run_log: relaunch it without `trace`".into(),
        ));
    }
    if !live.steam_ok {
        return Err(Error::PolicyViolation(format!(
            "the live launch in {id} is not steam.exe with only {STEAM_ARGS:?}: relaunch Steam that way"
        )));
    }
    if live.started_ms <= designated_ms {
        return Err(Error::PolicyViolation(format!(
            "the running Steam was launched before {id} was designated: stop it and launch steam.exe again"
        )));
    }
    Ok(())
}

/// The one window titled `SIGNIN_TITLE` in a `windows` list; None when there is none, Err(n)
/// when n > 1 carry the title (another program's look-alike: nothing is typed).
fn signin_window(list: &[Value]) -> std::result::Result<Option<&Value>, usize> {
    let found: Vec<&Value> = list
        .iter()
        .filter(|w| w["title"].as_str() == Some(SIGNIN_TITLE))
        .collect();
    match found.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(*one)),
        more => Err(more.len()),
    }
}

/// Why a `procs` list is refused.
#[derive(Debug, PartialEq)]
enum ProcsVerdict {
    /// Programs the designated environment may not have.
    Foreign(Vec<String>),
    /// Not exactly one steam.exe (how many there are).
    Steam(usize),
}

/// The trusted helper's `procs` list: every process is `allowed_image` (vmmate's helpers only the
/// trusted copies; a process whose image cannot be read counts as foreign), and exactly
/// one is steam.exe; its Windows pid.
fn check_procs(procs: &Value) -> std::result::Result<u64, ProcsVerdict> {
    let list = procs.as_array().cloned().unwrap_or_default();
    let mut foreign = Vec::new();
    let mut steam = Vec::new();
    for p in &list {
        let path = p["path"].as_str().unwrap_or("");
        let pid = p["pid"].as_u64().unwrap_or(0);
        if pid == 0 {
            continue; // the idle "process" some snapshots list
        }
        if path.is_empty() || !allowed_image(path) {
            let name = p["name"].as_str().unwrap_or("");
            foreign.push(format!(
                "{pid} {}",
                if path.is_empty() { name } else { path }
            ));
        } else if path.eq_ignore_ascii_case(STEAM_EXE) {
            steam.push(pid);
        }
    }
    if list.is_empty() {
        return Err(ProcsVerdict::Steam(0));
    }
    if !foreign.is_empty() {
        return Err(ProcsVerdict::Foreign(foreign));
    }
    match steam.as_slice() {
        [one] => Ok(*one),
        s => Err(ProcsVerdict::Steam(s.len())),
    }
}

/// Whether Windows process `pid` is `root` or descends from it, by the parent pids in `procs`
/// (bounded: a cycle or a reused pid cannot loop).
fn descends_from(procs: &Value, pid: u64, root: u64) -> bool {
    let parent: std::collections::HashMap<u64, u64> = procs
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|p| Some((p["pid"].as_u64()?, p["ppid"].as_u64()?)))
                .collect()
        })
        .unwrap_or_default();
    let mut cur = pid;
    for _ in 0..64 {
        if cur == 0 {
            return false;
        }
        if cur == root {
            return true;
        }
        match parent.get(&cur) {
            Some(&p) if p != cur => cur = p,
            _ => return false,
        }
    }
    false
}

/// The trusted helper's `focus` answer for window `hwnd`: it is the foreground window and the
/// keyboard focus is in it (the window or one of its children). Keys SendInput types go there.
/// (Steam's sign-in page is CEF: which of its fields has the focus is not visible to Win32; the
/// click and Tab put it in the account and password fields.)
pub fn focus_ok(f: &Value, hwnd: &Value) -> bool {
    hwnd.as_i64().is_some_and(|h| h != 0)
        && f["hwnd"] == *hwnd
        && f["foreground"] == *hwnd
        && f["focus_in_window"].as_bool() == Some(true)
}

/// Where `login_records`' bytes split into what is sent step by step: [the click | Ctrl+A and
/// the account | Tab, Ctrl+A, the password and Enter].
pub fn segment_ends(account: &str) -> [usize; 2] {
    [
        RECORD * 2,
        RECORD * (2 + 4 + account.encode_utf16().count()),
    ]
}

/// How much of the sign-in got typed.
#[derive(Debug, PartialEq)]
enum Typed {
    /// Only the click: the window or the focus was wrong before the account.
    Nothing,
    /// The account, not the password: the focus left before it.
    AccountOnly,
    All,
}

/// Write `bytes`, split at `ends`, to `pipe`: the first part at once, each later one after
/// `pause` and only if `ready(i)` (i = 1, 2). Stops at the first not ready. Returns how many
/// parts were written.
fn send_segments<W: Write>(
    pipe: &mut W,
    bytes: &[u8],
    ends: [usize; 2],
    pauses: [Duration; 2],
    mut ready: impl FnMut(usize) -> bool,
) -> std::io::Result<usize> {
    let [a, b] = ends;
    let parts = [&bytes[..a], &bytes[a..b], &bytes[b..]];
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(pauses[i - 1]);
            if !ready(i) {
                return Ok(i);
            }
        }
        pipe.write_all(part)?;
        pipe.flush()?;
    }
    Ok(parts.len())
}

/// Hand `records` to a fresh input pump of the environment: after the pump has had time to
/// start, the click; after a pause for the page to focus the field, the account, then the
/// password, each only if `ready(i)` (the sign-in window unchanged, in the foreground, with
/// the focus in it).
fn type_records(
    rt: &Runtime,
    id: &str,
    records: &Secret,
    ends: [usize; 2],
    ready: impl FnMut(usize) -> bool,
) -> Result<Typed> {
    let (mut pump, mut pipe) = rt.spawn_input_pump(id)?;
    let r = (|| -> std::io::Result<Typed> {
        // A pump replays records as it reads them: give it time to start so the click and the
        // keys are not replayed back to back.
        std::thread::sleep(Duration::from_millis(1500));
        let n = send_segments(
            &mut pipe,
            records.as_bytes(),
            ends,
            [Duration::from_millis(800), Duration::from_millis(400)],
            ready,
        )?;
        Ok(match n {
            0 | 1 => Typed::Nothing,
            2 => Typed::AccountOnly,
            _ => Typed::All,
        })
    })();
    drop(pipe);
    // The pump exits when its stdin closes, after replaying what it read.
    let t0 = Instant::now();
    loop {
        match pump.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if t0.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(50))
            }
            _ => {
                let _ = pump.kill();
                let _ = pump.wait();
                break;
            }
        }
    }
    // An I/O error names no data: only the operation.
    r.map_err(|e| Error::io("type into the Steam sign-in window", e))
}

/// The login Keychain, through the Security framework.
pub mod keychain {
    use std::ffi::c_void;

    use super::Secret;
    use crate::error::{Error, Result};

    type CFTypeRef = *const c_void;

    #[repr(C)]
    struct Opaque {
        _p: [u8; 0],
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFTypeRef;
        static kCFTypeDictionaryKeyCallBacks: Opaque;
        static kCFTypeDictionaryValueCallBacks: Opaque;
        fn CFDictionaryCreate(
            alloc: CFTypeRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            n: isize,
            kcb: *const Opaque,
            vcb: *const Opaque,
        ) -> CFTypeRef;
        fn CFStringCreateWithBytes(
            alloc: CFTypeRef,
            bytes: *const u8,
            len: isize,
            enc: u32,
            external: bool,
        ) -> CFTypeRef;
        fn CFGetTypeID(t: CFTypeRef) -> usize;
        fn CFDataGetTypeID() -> usize;
        fn CFDataGetLength(d: CFTypeRef) -> isize;
        fn CFDataGetBytePtr(d: CFTypeRef) -> *const u8;
        fn CFRelease(t: CFTypeRef);
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecClass: CFTypeRef;
        static kSecClassGenericPassword: CFTypeRef;
        static kSecAttrService: CFTypeRef;
        static kSecAttrAccount: CFTypeRef;
        static kSecReturnData: CFTypeRef;
        static kSecMatchLimit: CFTypeRef;
        static kSecMatchLimitOne: CFTypeRef;
        fn SecItemCopyMatching(query: CFTypeRef, result: *mut CFTypeRef) -> i32;
    }

    const UTF8: u32 = 0x0800_0100;

    struct Cf(CFTypeRef);
    impl Drop for Cf {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: an owned (Create/Copy) reference, released once.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cfstr(s: &str) -> Cf {
        // SAFETY: valid UTF-8 bytes of the given length; the string copies them.
        Cf(unsafe {
            CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, UTF8, false)
        })
    }

    /// What an OSStatus means for the person reading the error (never any item data).
    pub fn status_message(status: i32, service: &str) -> String {
        match status {
            -25300 => format!(
                "no Keychain item for service {service} and this account in the login keychain (add it in Keychain Access)"
            ),
            -128 | -25293 => format!(
                "access to the Keychain item {service} was denied or cancelled at macOS's prompt (approve it when prompted)"
            ),
            -25308 => format!(
                "the Keychain item {service} cannot be read now: the keychain is locked or no prompt can be shown"
            ),
            s => format!("reading the Keychain item {service} failed (OSStatus {s})"),
        }
    }

    /// The password of the generic-password item (`service`, `account`).
    pub fn password(service: &str, account: &str) -> Result<Secret> {
        let svc = cfstr(service);
        let acct = cfstr(account);
        if svc.0.is_null() || acct.0.is_null() {
            return Err(Error::InvalidArgument("Keychain query strings".into()));
        }
        // SAFETY: CoreFoundation/Security calls with objects owned by `Cf` guards and the
        // framework's constant keys; the returned data is checked to be CFData before use.
        unsafe {
            let keys = [
                kSecClass,
                kSecAttrService,
                kSecAttrAccount,
                kSecReturnData,
                kSecMatchLimit,
            ];
            let values = [
                kSecClassGenericPassword,
                svc.0,
                acct.0,
                kCFBooleanTrue,
                kSecMatchLimitOne,
            ];
            let query = Cf(CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                keys.len() as isize,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            ));
            if query.0.is_null() {
                return Err(Error::InvalidArgument("Keychain query".into()));
            }
            let mut out: CFTypeRef = std::ptr::null();
            let status = SecItemCopyMatching(query.0, &mut out);
            let data = Cf(out);
            if status != 0 {
                return Err(Error::PolicyViolation(status_message(status, service)));
            }
            if data.0.is_null() || CFGetTypeID(data.0) != CFDataGetTypeID() {
                return Err(Error::PolicyViolation(format!(
                    "the Keychain item {service} returned no password data"
                )));
            }
            let n = CFDataGetLength(data.0);
            let p = CFDataGetBytePtr(data.0);
            if n <= 0 || n > 4096 || p.is_null() {
                return Err(Error::PolicyViolation(format!(
                    "the Keychain item {service} holds no usable password"
                )));
            }
            let mut s = Secret::with_capacity(n as usize);
            s.push(std::slice::from_raw_parts(p, n as usize));
            // The CFData is immutable (it may be backed by shared or read-only memory), so it is
            // released, not wiped; securityd holds the item anyway.
            Ok(s)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE: &str = "Fake-pässwörd_42!";

    fn secret(s: &str) -> Secret {
        let mut x = Secret::with_capacity(s.len());
        x.push(s.as_bytes());
        x
    }

    fn decode(bytes: &[u8]) -> Vec<Input> {
        bytes
            .as_chunks::<RECORD>()
            .0
            .iter()
            .map(|c| Input::decode(c).expect("a valid record"))
            .collect()
    }

    #[test]
    fn records_click_select_type_tab_type_enter() {
        let r = login_records((100, 200), "someone_1", &secret(FAKE), true).unwrap();
        let recs = decode(r.as_bytes());
        assert_eq!(
            recs[0],
            Input::Button {
                x: 100,
                y: 200,
                button: 0,
                down: true
            }
        );
        let typed: String = String::from_utf16(
            &recs
                .iter()
                .filter_map(|i| match i {
                    Input::Char { unit } => Some(*unit),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        )
        .unwrap();
        // The pump gets exactly the account and the password, nothing more.
        assert_eq!(typed, format!("someone_1{FAKE}"));
        let tab = recs
            .iter()
            .position(|i| {
                *i == Input::Key {
                    vk: 0x09,
                    down: true,
                    extended: false,
                }
            })
            .unwrap();
        assert_eq!(tab, 6 + "someone_1".len());
        assert_eq!(
            recs.last(),
            Some(&Input::Key {
                vk: 0x0D,
                down: false,
                extended: false
            })
        );
        // Ctrl+A again in the password field, right after the Tab.
        assert_eq!(
            recs[tab + 2..tab + 6],
            [
                Input::Key {
                    vk: 0x11,
                    down: true,
                    extended: false
                },
                Input::Key {
                    vk: 0x41,
                    down: true,
                    extended: false
                },
                Input::Key {
                    vk: 0x41,
                    down: false,
                    extended: false
                },
                Input::Key {
                    vk: 0x11,
                    down: false,
                    extended: false
                },
            ]
        );
        // Sized exactly: no reallocation left a copy behind.
        assert_eq!(r.len(), r.0.capacity());
    }

    /// The redaction test: whatever steam_login returns or fails with, and how a secret
    /// prints, never holds what was typed.
    #[test]
    fn nothing_typed_reaches_the_result_or_errors() {
        let s = secret(FAKE);
        assert_eq!(format!("{s:?}"), "Secret(<redacted>)");
        let r = login_records((1, 2), "acct_x", &s, true).unwrap();
        assert_eq!(format!("{r:?}"), "Secret(<redacted>)");
        // Errors about the Keychain item name the service, never its data.
        for st in [-25300, -128, -25293, -25308, -1] {
            let m = keychain::status_message(st, KEYCHAIN_SERVICE);
            assert!(!m.contains(FAKE) && m.contains(KEYCHAIN_SERVICE), "{m}");
        }
        let mut not_utf8 = Secret::with_capacity(2);
        not_utf8.push(&[0xff, 0xfe]);
        for e in [
            login_records((0, 0), "a_b_c", &not_utf8, true).unwrap_err(),
            login_records((0, 0), "a_b_c", &Secret::with_capacity(0), true).unwrap_err(),
        ] {
            assert!(!e.to_string().contains(FAKE));
            assert!(!e.to_string().contains('\u{fffd}'));
        }
        // The tool's results are built only from the env id, booleans and timings; check
        // the shapes the tool returns serialise without the secret.
        for v in [
            json!({"env": "e", "signed_in": true, "typed": true, "waited_ms": 5}),
            json!({"env": "e", "signed_in": false, "typed": true, "waited_ms": 5, "next": "x"}),
        ] {
            assert!(!v.to_string().contains(FAKE));
        }
        // An I/O error while typing names only the operation.
        let e = Error::io(
            "type into the Steam sign-in window",
            std::io::Error::from(std::io::ErrorKind::BrokenPipe),
        );
        assert!(!e.to_string().contains(FAKE), "{e}");
    }

    #[test]
    fn drop_wipes_the_whole_buffer() {
        let mut v = vec![0x5au8; 32];
        wipe(&mut v);
        assert!(v.iter().all(|&b| b == 0));
        let mut s = secret(FAKE);
        s.wipe_all();
        let cap = s.0.capacity();
        // SAFETY: the Vec still owns `cap` initialised (zeroed) bytes.
        let after = unsafe { std::slice::from_raw_parts(s.0.as_ptr(), cap) };
        assert!(
            cap >= FAKE.len() && after.iter().all(|&b| b == 0),
            "not wiped"
        );
    }

    /// Anything but a plain launch of Steam's own client, and any agent input, ends the
    /// designation.
    #[test]
    fn what_revokes_the_designation() {
        let steam = json!({"env": "e", "exe": "c:\\program files (x86)\\steam\\STEAM.EXE"});
        assert!(!revokes("launch", &steam));
        let documented = json!({"env": "e", "exe": STEAM_EXE,
            "args": ["-cef-disable-gpu", "-cef-disable-gpu-compositing", "-websocket"],
            "ready_ms": 30000, "display": "headless"});
        assert!(!revokes("launch", &documented));
        // any run, steam.exe's too (it may join the live server with any arguments)
        assert!(revokes("run", &steam));
        assert!(revokes("run", &documented));
        // what the menu bar's Open and its Cancel send (a refused or no-op Cancel ends nothing)
        for t in ["profile_explain", "runtime_cancel"] {
            assert!(!revokes(t, &json!({"env": "e", "exe": STEAM_EXE})), "{t}");
        }
        let other = json!({"env": "e", "exe": "C:\\vmmate\\install\\keylog.exe"});
        for t in ["launch", "run"] {
            assert!(revokes(t, &other), "{t}");
        }
        // steam.exe with a URL, a game, another IPC name, a trace, or odd arguments
        for args in [
            json!(["steam://rungameid/440"]),
            json!(["-applaunch", "440"]),
            json!(["-master_ipc_name_override", "x"]),
            json!(["-cef-enable-debugging"]),
            json!(["-silent", "steam://open/console"]),
            json!("-silent"),
            json!([1]),
        ] {
            let a = json!({"env": "e", "exe": STEAM_EXE, "args": args});
            assert!(revokes("launch", &a), "{a}");
        }
        for trace in [json!("+key"), json!(""), json!(true)] {
            let a = json!({"env": "e", "exe": STEAM_EXE, "trace": trace});
            assert!(revokes("launch", &a), "{a}");
        }
        assert!(!revokes(
            "launch",
            &json!({"env": "e", "exe": STEAM_EXE, "args": ["-SILENT", "-noverifyfiles"], "trace": null})
        ));
        // options that load native DLLs from the guest-writable system32 (or the HUD's)
        for (k, v) in [
            ("d3d11", json!("vmmate")),
            ("d3d9", json!("vmmate")),
            ("d3d9", json!(1)),
            ("hud", json!(true)),
            ("hud", json!("yes")),
        ] {
            let mut a = json!({"env": "e", "exe": STEAM_EXE});
            a[k] = v;
            assert!(revokes("launch", &a), "{a}");
        }
        assert!(!revokes(
            "launch",
            &json!({"env": "e", "exe": STEAM_EXE, "d3d11": "wine", "d3d9": null, "hud": false})
        ));
        assert!(launch_keeps(STEAM_EXE, &[], None, true));
        assert!(!launch_keeps(STEAM_EXE, &[], None, false));
        // a tool this list does not know (a new one) revokes
        assert!(revokes("some_new_tool", &json!({"env": "e"})));
        for t in [
            "install",
            "fetch_installer",
            "install_dependency",
            "recipe_run",
            "app_setup",
            "env_reset",
            "env_destroy",
            "click",
            "type",
            "set_text",
            "key",
            "menu",
            "close",
            "serial_attach",
            "share_request",
        ] {
            assert!(revokes(t, &json!({"env": "e"})), "{t}");
        }
        // foreground input (focus, the default, or not; any hold) revokes like posted input:
        // it activates a guest window and is the environment's keyboard and mouse
        for t in ["click", "key", "type"] {
            for extra in [
                json!({"focus": true}),
                json!({"focus": false}),
                json!({"focus": true, "hold_ms": 500}),
                json!({"hold_ms": 0, "sync": true}),
            ] {
                let mut a = json!({"env": "e", "hwnd": 1, "key": "a", "text": "x"});
                for (k, v) in extra.as_object().unwrap() {
                    a[k] = v.clone();
                }
                assert!(revokes(t, &a), "{t} {a}");
            }
        }
        for t in [
            "windows",
            "screenshot",
            "wait_window",
            "present",
            "stop",
            "status",
            "steam_login",
            "share_list",
            "share_revoke",
        ] {
            assert!(!revokes(t, &json!({"env": "e"})), "{t}");
        }
    }

    /// steam_login refuses an environment holding any mapped or device grant (batch u review).
    #[test]
    fn grants_of_the_environment_are_found() {
        let home = std::env::temp_dir().join(format!("vmm-steam-grants-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("envs")).unwrap();
        for e in ["00aa", "00ab"] {
            std::fs::write(home.join("envs").join(format!("{e}.json")), b"{}").unwrap();
        }
        assert_eq!(grants_held(&home, "00aa"), None);
        let st = crate::grants::Store::new(&home);
        st.add_device("00ab", "clipboard", None, "cli").unwrap();
        assert_eq!(grants_held(&home, "00aa"), None);
        st.add_device("00aa", "controllers", None, "cli").unwrap();
        assert_eq!(
            grants_held(&home, "00aa").as_deref(),
            Some("a controllers grant")
        );
        // an unreadable store fails closed
        std::fs::write(home.join("device-grants.json"), b"{").unwrap();
        assert!(grants_held(&home, "00ac").is_some());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A game Steam started (in `steamapps`), or anything outside Steam's, Wine's and vmmate's
    /// own programs, is foreign in the designated environment.
    #[test]
    fn game_and_foreign_processes_are_refused() {
        for ok in [
            STEAM_EXE,
            "C:\\Program Files (x86)\\Steam\\bin\\cef\\cef.win7x64\\steamwebhelper.exe",
            "c:/program files (x86)/steam/bin/gldriverquery64.exe",
            "C:\\windows\\system32\\services.exe",
            "C:\\windows\\syswow64\\conhost.exe",
            "C:\\vmmate\\staged\\vmmate\\helper.exe",
        ] {
            assert!(allowed_image(ok), "{ok}");
        }
        for bad in [
            "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Game\\game.exe",
            "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Game\\steam.exe",
            "C:\\Program Files (x86)\\Steam\\keylog.exe",
            "C:\\windows\\system32\\cmd.exe",
            "C:\\users\\vmmate\\services.exe",
            "C:\\windows\\system32\\..\\..\\evil\\services.exe",
            "C:\\Program Files (x86)\\Steam\\..\\x\\steam.exe",
            "C:\\vmmate\\install\\steam.exe",
            "",
        ] {
            assert!(!allowed_image(bad), "{bad}");
        }
        // the controller runs only the trusted copies: a process of the guest-writable ones is
        // a guest's
        assert!(!allowed_image("C:\\vmmate\\helper.exe"));
        assert!(allowed_image("C:\\vmmate\\staged\\vmmate\\x86\\helper.exe"));
        assert!(!allowed_image("C:\\vmmate\\x86\\helper.exe"));
        assert!(windows_path("C:\\x.exe") && windows_path("z:/a"));
        assert!(!windows_path("/bin/sh") && !windows_path("wineserver"));

        let steam = json!({"pid": 32, "ppid": 0, "name": "steam.exe", "path": STEAM_EXE});
        let web = json!({"pid": 48, "ppid": 32, "name": "steamwebhelper.exe",
            "path": "C:\\Program Files (x86)\\Steam\\bin\\cef\\cef.win7x64\\steamwebhelper.exe"});
        let svc = json!({"pid": 8, "ppid": 0, "name": "services.exe",
            "path": "C:\\windows\\system32\\services.exe"});
        let game = json!({"pid": 80, "ppid": 32, "name": "hl2.exe",
            "path": "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Half-Life 2\\hl2.exe"});
        assert_eq!(check_procs(&json!([svc, steam, web])), Ok(32));
        assert!(matches!(
            check_procs(&json!([svc, steam, web, game])),
            Err(ProcsVerdict::Foreign(f)) if f.len() == 1 && f[0].contains("hl2.exe")
        ));
        // an image that cannot be read counts as foreign
        let blank = json!({"pid": 90, "ppid": 32, "name": "x.exe", "path": ""});
        assert!(matches!(
            check_procs(&json!([steam, blank])),
            Err(ProcsVerdict::Foreign(_))
        ));
        let steam2 = json!({"pid": 64, "ppid": 0, "name": "steam.exe", "path": STEAM_EXE});
        assert_eq!(
            check_procs(&json!([steam, steam2])),
            Err(ProcsVerdict::Steam(2))
        );
        assert_eq!(check_procs(&json!([svc])), Err(ProcsVerdict::Steam(0)));
        assert_eq!(check_procs(&json!([])), Err(ProcsVerdict::Steam(0)));
    }

    /// Exactly one sign-in window, owned by the live steam.exe or a process it started.
    #[test]
    fn one_signin_window_owned_by_steam() {
        let w = |hwnd: i64, pid: u64, title: &str| json!({"hwnd": hwnd, "pid": pid, "title": title, "rect": [0, 0, 700, 440]});
        let list = vec![w(1, 48, "Steam"), w(2, 48, SIGNIN_TITLE)];
        assert_eq!(signin_window(&list).unwrap().unwrap()["hwnd"], 2);
        assert_eq!(signin_window(&[w(1, 48, "Steam")]), Ok(None));
        let two = vec![w(2, 48, SIGNIN_TITLE), w(3, 96, SIGNIN_TITLE)];
        assert_eq!(signin_window(&two), Err(2));

        let procs = json!([
            {"pid": 32, "ppid": 4, "path": STEAM_EXE},
            {"pid": 48, "ppid": 32, "path": "x"},
            {"pid": 56, "ppid": 48, "path": "x"},
            {"pid": 96, "ppid": 4, "path": "x"},
            {"pid": 100, "ppid": 100, "path": "x"},
            {"pid": 104, "ppid": 108, "path": "x"},
            {"pid": 108, "ppid": 104, "path": "x"},
        ]);
        assert!(descends_from(&procs, 32, 32));
        assert!(descends_from(&procs, 56, 32));
        assert!(!descends_from(&procs, 96, 32));
        assert!(!descends_from(&procs, 0, 32));
        assert!(!descends_from(&procs, 777, 32));
        // self-parented and cyclic chains end
        assert!(!descends_from(&procs, 100, 32));
        assert!(!descends_from(&procs, 104, 32));
    }

    /// Typing goes on only while the sign-in window is in the foreground with the focus in it:
    /// a wrong focus before the account types nothing; before the password, not the password.
    #[test]
    fn wrong_focus_stops_the_typing() {
        let h = json!(4242);
        let f = |fg: i64, inside: bool| json!({"hwnd": 4242, "foreground": fg, "active": 4242, "focus": 7, "focus_in_window": inside});
        assert!(focus_ok(&f(4242, true), &h));
        assert!(!focus_ok(&f(9999, true), &h), "another window in front");
        assert!(!focus_ok(&f(4242, false), &h), "focus outside the window");
        assert!(!focus_ok(&json!({"error": "x"}), &h));
        assert!(!focus_ok(&f(0, true), &json!(0)));
        assert!(!focus_ok(
            &json!({"hwnd": 1, "foreground": 4242, "focus_in_window": true}),
            &h
        ));

        let account = "acct_x";
        let recs = login_records((5, 6), account, &secret(FAKE), true).unwrap();
        let ends = segment_ends(account);
        let chars = |b: &[u8]| -> String {
            String::from_utf16(
                &decode(b)
                    .iter()
                    .filter_map(|i| match i {
                        Input::Char { unit } => Some(*unit),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap()
        };
        let no = [Duration::ZERO; 2];
        // focus wrong before the account: only the click went out
        let mut out = Vec::new();
        let n = send_segments(&mut out, recs.as_bytes(), ends, no, |_| false).unwrap();
        assert_eq!((n, out.len()), (1, RECORD * 2));
        assert_eq!(chars(&out), "");
        // focus lost before the password: the account, never the password
        let mut out = Vec::new();
        let n = send_segments(&mut out, recs.as_bytes(), ends, no, |i| i < 2).unwrap();
        assert_eq!(n, 2);
        assert_eq!(chars(&out), account);
        assert!(
            !decode(&out)
                .iter()
                .any(|i| matches!(i, Input::Key { vk: 0x09, .. }))
        );
        // all good: everything, asked before each field
        let mut asked = Vec::new();
        let mut out = Vec::new();
        let n = send_segments(&mut out, recs.as_bytes(), ends, no, |i| {
            asked.push(i);
            true
        })
        .unwrap();
        assert_eq!((n, asked), (3, vec![1, 2]));
        assert_eq!(out, recs.as_bytes());
        assert_eq!(chars(&out), format!("{account}{FAKE}"));
        wipe(&mut out);
    }

    /// The live launch must be a plain, untraced Steam launch made after the designation.
    #[test]
    fn live_launch_must_follow_the_designation() {
        use crate::runtime::LiveLaunch;
        let ok = LiveLaunch {
            traced: false,
            started_ms: 2000,
            steam_ok: true,
        };
        assert!(live_verdict(Some(ok), 1000, "e").is_ok());
        assert_eq!(
            live_verdict(None, 1000, "e").unwrap_err().kind(),
            "invalid_argument"
        );
        for (bad, why) in [
            (
                LiveLaunch {
                    started_ms: 1000,
                    ..ok
                },
                "before",
            ),
            (
                LiveLaunch {
                    started_ms: 500,
                    ..ok
                },
                "before",
            ),
            (LiveLaunch { traced: true, ..ok }, "trace"),
            (
                LiveLaunch {
                    steam_ok: false,
                    ..ok
                },
                "steam.exe with only",
            ),
        ] {
            let e = live_verdict(Some(bad), 1000, "e").unwrap_err();
            assert!(e.to_string().contains(why), "{e}");
        }
    }

    #[test]
    fn designation_carries_its_time() {
        let home = std::env::temp_dir().join(format!("steamlogin-des-{}", std::process::id()));
        let p = designation_path(&home);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "abc\n").unwrap();
        assert_eq!(designation(&home), None, "an old file without a time");
        assert_eq!(designated(&home), None);
        std::fs::write(&p, "abc\n1791900000000\n").unwrap();
        assert_eq!(designation(&home), Some(("abc".into(), 1_791_900_000_000)));
        assert_eq!(designated(&home).as_deref(), Some("abc"));
        revoke(&home);
        assert_eq!(designated(&home), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The child `traced_live_process_is_found` starts: this test binary, which (unlike Apple's
    /// platform binaries such as /bin/sleep) shows its environment in KERN_PROCARGS2, as the
    /// engine's processes do.
    #[test]
    #[ignore = "a child process of traced_live_process_is_found"]
    fn sleeper_child() {
        if std::env::var_os("STEAMLOGIN_SLEEPER").is_some() {
            std::thread::sleep(Duration::from_secs(30));
        }
    }

    /// Live tracing: a process started with a tracing environment is found even when nothing
    /// in the prefix says so any more (KERN_PROCARGS2), the controller's own values are not.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "test-only children, not engine processes"
    )]
    fn traced_live_process_is_found() {
        let me = std::env::current_exe().unwrap();
        let spawn = |vars: &[(&str, &str)]| {
            let mut c = std::process::Command::new(&me);
            c.args([
                "--ignored",
                "--exact",
                "steamlogin::tests::sleeper_child",
                "--test-threads=1",
            ])
            .env_clear()
            .env("STEAMLOGIN_SLEEPER", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
            for (k, v) in vars {
                c.env(k, v);
            }
            c.spawn().unwrap()
        };
        let mut clean = spawn(&[
            ("WINEDEBUG", "-all,err+all"),
            ("__CX_UNIX_WINEDLLOVERRIDES", "explorer.exe=b"),
            ("WINEDLLOVERRIDES", "mscoree,mshtml="),
            ("WINEPREFIX", "/x"),
        ]);
        let mut traced = spawn(&[("WINEDEBUG", "-all,+key,+msg")]);
        let mut nt = spawn(&[
            ("VMMATE_NT_TRACE", "/tmp/t"),
            ("__CX_UNIX_WINEDEBUG", "+server"),
        ]);
        let pids = [clean.id() as i32, traced.id() as i32, nt.id() as i32];
        let found = live_tracing(&pids);
        for c in [&mut clean, &mut traced, &mut nt] {
            let _ = c.kill();
            let _ = c.wait();
        }
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[0].starts_with(&format!("pid {}: WINEDEBUG", pids[1])),
            "{found:?}"
        );
        assert!(
            found[1].contains("VMMATE_NT_TRACE") && found[1].contains("__CX_UNIX_WINEDEBUG"),
            "{found:?}"
        );
        // a process that is gone is no finding
        assert!(live_tracing(&[pids[1]]).is_empty());

        // start times: a process started after the designation passes, one before does not
        // (not this test binary: programs next to it count as vmmate's own and are skipped)
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        assert!(older_than(&[std::process::id() as i32], u64::MAX).is_empty());
        let now = crate::run::now_ms();
        let before = older_than(&[pid], now.saturating_sub(60_000));
        let after = older_than(&[pid], now + 60_000);
        let _ = child.kill();
        let _ = child.wait();
        assert!(before.is_empty(), "{before:?}");
        assert_eq!(after, vec![format!("pid {pid}")]);

        // the variables themselves
        assert!(!tracing_var("WINEDEBUG", ""));
        assert!(!tracing_var("WINEDEBUG", "-all"));
        assert!(!tracing_var("WINEDEBUG", "-all,err+all,fixme-all"));
        assert!(!tracing_var("dyld_file", "0x1,0x2"));
        assert!(tracing_var("WINEDEBUG", "+all"));
        assert!(tracing_var("WINEDEBUG", "-all,trace+key"));
        assert!(tracing_var("WINEDEBUG", "warn+all"));
        assert!(tracing_var("VMMATE_NT_TRACE_MB", "9"));
        assert!(tracing_var("__CX_UNIX_VMMATE_NT_TRACE", "/x"));
        assert!(tracing_var("DYLD_INSERT_LIBRARIES", "/x.dylib"));
        assert!(tracing_var("DYLD_LIBRARY_PATH", "/x"));
        assert!(tracing_var("WINEDLLPATH", "/x"));
        assert!(tracing_var("WINESERVER", "/x/wineserver"));
        // DLL overrides: only builtin or disabled entries pass (Wine reads the first letter)
        assert!(!tracing_var("__CX_UNIX_WINEDLLOVERRIDES", "explorer.exe=b"));
        assert!(!tracing_var("WINEDLLOVERRIDES", "mscoree,mshtml="));
        assert!(!tracing_var("WINEDLLOVERRIDES", ""));
        assert!(tracing_var("__CX_UNIX_WINEDLLOVERRIDES", "x=n"));
        assert!(tracing_var("WINEDLLOVERRIDES", "mscoree=;d3d11,dxgi=n,b"));
        assert!(tracing_var("WINEDLLOVERRIDES", "user32=b,N"));
        assert!(tracing_var("__CX_UNIX_FOO", "1"));
        assert!(!tracing_var("PATH", "/bin"));
        // every string after the executable path counts, argv too (a rewritten argument area
        // cannot hide the environment's start)
        let mut block = 2i32.to_ne_bytes().to_vec();
        block.extend_from_slice(b"/bin/x\0\0\0WINEDEBUG=+key\0arg\0HOME=/h\0WINEDEBUG=+msg\0");
        assert_eq!(tracing_vars(&block), vec!["WINEDEBUG".to_string()]);
        let mut block = 1i32.to_ne_bytes().to_vec();
        block.extend_from_slice(b"/bin/x\0\0\0\0HOME=/h\0DYLD_INSERT_LIBRARIES=/k.dylib\0");
        assert_eq!(
            tracing_vars(&block),
            vec!["DYLD_INSERT_LIBRARIES".to_string()]
        );
        // a wineserver with its request log on
        let mut block = 2i32.to_ne_bytes().to_vec();
        block.extend_from_slice(b"/e/bin/wineserver\0\0/e/bin/wineserver\0-d2\0HOME=/h\0");
        assert_eq!(tracing_vars(&block), vec!["wineserver -d".to_string()]);
        let mut block = 2i32.to_ne_bytes().to_vec();
        block.extend_from_slice(b"/e/bin/wineserver\0\0/e/bin/wineserver\0-f\0HOME=/h\0");
        assert!(tracing_vars(&block).is_empty());
        assert_eq!(
            tracing_vars(b"\x01"),
            vec!["(no argument block)".to_string()]
        );
    }

    /// The input pumps' helper is a verified copy below the write-denied `staged`: a tampered
    /// copy, a planted link on the way or a C: pointing elsewhere is refused.
    #[test]
    fn tampered_helper_is_refused() {
        use crate::runtime::{TRUSTED_HELPER_DIR, stage_trusted, verify_trusted};
        use std::os::unix::fs::symlink;
        let env = std::env::temp_dir().join(format!("steamlogin-helper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&env);
        std::fs::create_dir_all(env.join("drive_c/vmmate")).unwrap();
        std::fs::create_dir_all(env.join("dosdevices")).unwrap();
        symlink("../drive_c", env.join("dosdevices/c:")).unwrap();
        let good = b"MZ the controller's helper".to_vec();
        let cap = b"MZ the controller's capture.dll".to_vec();
        let files = [
            ("helper.exe", good.clone()),
            ("x64/capture.dll", cap.clone()),
        ];
        let want = [
            ("helper.exe", crate::util::sha256_hex(&good)),
            ("x64/capture.dll", crate::util::sha256_hex(&cap)),
        ];
        let stage_trusted_helper = |env: &std::path::Path, _: &Vec<u8>| stage_trusted(env, &files);
        let verify_trusted_helper =
            |env: &std::path::Path, w: &[(&str, String)]| verify_trusted(env, w);
        stage_trusted_helper(&env, &good).unwrap();
        assert_eq!(
            std::fs::read(env.join(TRUSTED_HELPER_DIR).join("x64/capture.dll")).unwrap(),
            cap
        );
        let dst = env.join(TRUSTED_HELPER_DIR).join("helper.exe");
        assert_eq!(std::fs::read(&dst).unwrap(), good);
        verify_trusted_helper(&env, &want[..]).unwrap();
        // replaced bytes: refused; staging again restores them
        let mut perm = std::fs::metadata(&dst).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o644);
        std::fs::set_permissions(&dst, perm).unwrap();
        std::fs::write(&dst, b"MZ a keylogger").unwrap();
        let e = verify_trusted_helper(&env, &want[..]).unwrap_err();
        assert_eq!(e.kind(), "hash_mismatch", "{e}");
        stage_trusted_helper(&env, &good).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), good);
        // a replaced capture.dll (loaded into the apps the helper hooks): refused too
        let cdst = env.join(TRUSTED_HELPER_DIR).join("x64/capture.dll");
        std::fs::remove_file(&cdst).unwrap();
        std::fs::write(&cdst, b"MZ evil hook").unwrap();
        let e = verify_trusted_helper(&env, &want[..]).unwrap_err();
        assert!(e.to_string().contains("x64/capture.dll"), "{e}");
        stage_trusted_helper(&env, &good).unwrap();
        // the copy swapped for a link to a file with the right bytes: not followed
        let elsewhere = env.join("elsewhere.exe");
        std::fs::write(&elsewhere, &good).unwrap();
        std::fs::remove_file(&dst).unwrap();
        symlink(&elsewhere, &dst).unwrap();
        assert!(verify_trusted_helper(&env, &want[..]).is_err());
        stage_trusted_helper(&env, &good).unwrap();
        assert!(
            !std::fs::symlink_metadata(&dst)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // the identical copy with a second name (a hard link from a guest-writable place, a
        // path the sandbox's rules may let a guest write the same bytes through): refused, and
        // staging rewrites it as a file of its own instead of reusing it
        let second = env.join("drive_c/second-name.exe");
        std::fs::hard_link(&dst, &second).unwrap();
        let e = verify_trusted_helper(&env, &want[..]).unwrap_err();
        assert!(e.to_string().contains("hard links"), "{e}");
        stage_trusted_helper(&env, &good).unwrap();
        assert_eq!(
            std::os::unix::fs::MetadataExt::nlink(&std::fs::symlink_metadata(&dst).unwrap()),
            1
        );
        assert_eq!(std::fs::read(&dst).unwrap(), good);
        verify_trusted_helper(&env, &want[..]).unwrap();
        // the staging root replaced by a link: nothing is written through it; the link is not
        // adopted, the controller makes the root again
        std::fs::remove_dir_all(env.join("drive_c/vmmate/staged")).unwrap();
        std::fs::create_dir_all(env.join("other/vmmate")).unwrap();
        std::fs::write(env.join("other/vmmate/sentinel"), b"keep").unwrap();
        symlink(env.join("other"), env.join("drive_c/vmmate/staged")).unwrap();
        stage_trusted_helper(&env, &good).unwrap();
        assert!(!env.join("other/vmmate/helper.exe").exists());
        assert_eq!(
            std::fs::read(env.join("other/vmmate/sentinel")).unwrap(),
            b"keep"
        );
        assert!(
            std::fs::symlink_metadata(env.join("drive_c/vmmate/staged"))
                .unwrap()
                .is_dir()
        );
        // a directory below the root replaced by a link: nothing is written through it
        std::fs::remove_dir_all(env.join("drive_c/vmmate/staged/vmmate")).unwrap();
        symlink(
            env.join("other/vmmate"),
            env.join("drive_c/vmmate/staged/vmmate"),
        )
        .unwrap();
        assert!(stage_trusted_helper(&env, &good).is_err());
        assert!(!env.join("other/vmmate/helper.exe").exists());
        assert_eq!(
            std::fs::read(env.join("other/vmmate/sentinel")).unwrap(),
            b"keep"
        );
        std::fs::remove_file(env.join("drive_c/vmmate/staged/vmmate")).unwrap();
        stage_trusted_helper(&env, &good).unwrap();
        // C: pointing elsewhere: refused although the copy is right
        std::fs::remove_file(env.join("dosdevices/c:")).unwrap();
        symlink("../drive_x", env.join("dosdevices/c:")).unwrap();
        let e = verify_trusted_helper(&env, &want[..]).unwrap_err();
        assert!(e.to_string().contains("C:"), "{e}");
        // which a guest cannot undo (the sandbox denies removing it): staging puts it back
        stage_trusted_helper(&env, &good).unwrap();
        assert_eq!(
            std::fs::read_link(env.join("dosdevices/c:")).unwrap(),
            std::path::Path::new("../drive_c")
        );
        // so too a missing one, and a C:\vmmate a guest made a link where it was missing
        std::fs::remove_file(env.join("dosdevices/c:")).unwrap();
        std::fs::remove_dir_all(env.join("drive_c/vmmate")).unwrap();
        std::fs::create_dir_all(env.join("other2/staged/vmmate")).unwrap();
        symlink(env.join("other2"), env.join("drive_c/vmmate")).unwrap();
        stage_trusted_helper(&env, &good).unwrap();
        assert!(
            std::fs::symlink_metadata(env.join("drive_c/vmmate"))
                .unwrap()
                .is_dir()
        );
        assert!(!env.join("other2/staged/vmmate/helper.exe").exists());
        verify_trusted_helper(&env, &want[..]).unwrap();
        // a directory made where c: was missing cannot be replaced: refused
        std::fs::remove_file(env.join("dosdevices/c:")).unwrap();
        std::fs::create_dir_all(env.join("dosdevices/c:/x")).unwrap();
        let e = stage_trusted_helper(&env, &good).unwrap_err();
        assert!(e.to_string().contains("dosdevices/c:"), "{e}");
        let _ = std::fs::remove_dir_all(&env);
    }

    /// no-bottles §3.6 A3 (review T2): a profile's `AppDefaults\<game.exe>\DllOverrides`
    /// native entry passes the scan; the same for Steam's programs, vmmate's helper, a program
    /// of system32, a name Wine's case folding could turn into Steam's, a global `DllOverrides`
    /// native entry and `AppInit_DLLs` still count.
    #[test]
    fn game_appdefaults_pass_the_registry_scan() {
        let d = std::env::temp_dir().join(format!("steamlogin-appdef-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("drive_c/windows/system32")).unwrap();
        std::fs::write(d.join("drive_c/windows/system32/Explorer.exe"), b"MZ").unwrap();
        std::fs::write(d.join("system.reg"), "").unwrap();
        let key = |exe: &str| {
            format!(
                "[Software\\\\Wine\\\\AppDefaults\\\\{exe}\\\\DllOverrides] 1\n\"dinput8\"=\"native,builtin\"\n"
            )
        };
        std::fs::write(
            d.join("user.reg"),
            key("Game2.exe") + &key("hl2-win64-shipping.exe"),
        )
        .unwrap();
        // exempt only what vmmate wrote, and only while profiles are on
        let state = |v: &str| -> crate::appdefaults::Choices {
            serde_json::from_str(&format!(
                r#"{{"game2.exe": [["dinput8", "{v}"]], "hl2-win64-shipping.exe": [["dinput8", "n,b"]]}}"#
            ))
            .unwrap()
        };
        let none = crate::appdefaults::Choices::new();
        assert!(
            !guest_env_overrides_with(&d, &|_| true, true, &none).is_empty(),
            "no state"
        );
        // a state file the guest forged in the environment's tree counts for nothing
        std::fs::write(
            d.join(".vmmate-appdefaults.json"),
            serde_json::to_vec(&state("n,b")).unwrap(),
        )
        .unwrap();
        assert!(
            !guest_env_overrides_with(&d, &|_| true, true, &none).is_empty(),
            "a forged in-environment state file"
        );
        let ad = state("n");
        assert!(
            !guest_env_overrides_with(&d, &|_| true, true, &ad).is_empty(),
            "a value other than the one vmmate wrote"
        );
        let ad = state("n,b");
        assert!(guest_env_overrides_with(&d, &|_| true, true, &ad).is_empty());
        assert!(
            !guest_env_overrides_with(&d, &|_| true, false, &ad).is_empty(),
            "profiles off: nothing exempt"
        );
        std::fs::write(
            d.join("user.reg"),
            key("game2.exe") + "\"winhttp\"=\"native\"\n",
        )
        .unwrap();
        assert!(
            !guest_env_overrides_with(&d, &|_| true, true, &ad).is_empty(),
            "a DLL vmmate did not write next to one it did"
        );
        for bad in [
            key("steam.exe"),
            key("STEAMWEBHELPER.EXE"),
            key("gameoverlayui.exe"),
            key("helper.exe"),
            key("explorer.exe"),
            key("\u{17f}team.exe"),
            key("game.exe\\\\x"),
            "[Software\\\\Wine\\\\DllOverrides] 1\n\"dinput8\"=\"native\"\n".to_string(),
            "[Software\\\\Wine\\\\AppDefaults\\\\game2.exe\\\\DllOverrides] 1\n\"dinput8\"=hex(1):6e,00\n".to_string(),
            "[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Windows] 1\n\"AppInit_DLLs\"=\"c:\\\\x.dll\"\n".to_string(),
        ] {
            std::fs::write(d.join("user.reg"), key("game2.exe") + &bad).unwrap();
            assert!(!guest_env_overrides(&d, &|_| true, &Default::default()).is_empty(), "{bad}");
        }
        // system32 as a link: not listed, every name counts as a system program (fail closed)
        std::fs::write(d.join("user.reg"), key("game2.exe")).unwrap();
        std::fs::rename(d.join("drive_c/windows/system32"), d.join("real32")).unwrap();
        std::os::unix::fs::symlink(d.join("real32"), d.join("drive_c/windows/system32")).unwrap();
        assert!(!guest_env_overrides(&d, &|_| true, &Default::default()).is_empty());
        std::fs::remove_file(d.join("drive_c/windows/system32")).unwrap();
        std::fs::rename(d.join("real32"), d.join("drive_c/windows/system32")).unwrap();
        // in system.reg the exemption does not apply
        std::fs::write(d.join("user.reg"), "").unwrap();
        std::fs::write(d.join("system.reg"), key("game2.exe")).unwrap();
        assert!(!guest_env_overrides(&d, &|_| true, &Default::default()).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// docs/specs/registry-text-scan.md section 6 through the files and the controller's own
    /// predicates (the full T-table runs on Linux in crate vmmate-regscan): missing files, T19's
    /// system32 case, T21 and T22.
    #[test]
    fn registry_scan_t_table_through_the_files() {
        let d = std::env::temp_dir().join(format!("steamlogin-ttable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("drive_c/windows/syswow64")).unwrap();
        let none = crate::appdefaults::Choices::new();
        // REG-20: no files, nothing found
        assert!(guest_env_overrides_with(&d, &|_| true, true, &none).is_empty());
        let key = "[Software\\\\Wine\\\\AppDefaults\\\\game2.exe\\\\DllOverrides] 1\n\"d3d9\"=\"native\"\n";
        std::fs::write(d.join("user.reg"), key).unwrap();
        let ad: crate::appdefaults::Choices =
            serde_json::from_str(r#"{"game2.exe": [["d3d9", "n"]]}"#).unwrap();
        // T18, then T19: the same name in syswow64 is a system program
        assert!(guest_env_overrides_with(&d, &|_| true, true, &ad).is_empty());
        std::fs::write(d.join("drive_c/windows/syswow64/GAME2.EXE"), b"MZ").unwrap();
        assert_eq!(
            guest_env_overrides_with(&d, &|_| true, true, &ad),
            vec!["\"d3d9\""]
        );
        // T21, T22, through the real tracing predicate (WINEDEBUG=-all alone is the controller's)
        std::fs::write(d.join("user.reg"), b"[Environment] 1\n\"A\"=\"\xff\"\n").unwrap();
        assert_eq!(
            guest_env_overrides_with(&d, &|_| true, true, &ad),
            vec!["user.reg (not UTF-8)"]
        );
        std::fs::write(
            d.join("user.reg"),
            "[X] 1\n\"\u{2c73}inedebug\"=\"-all\"\n\"DYLD_X\"=\"\"\n",
        )
        .unwrap();
        std::fs::write(d.join("system.reg"), "[X] 1\n\"A\"=\"\0\"\n").unwrap();
        assert_eq!(
            guest_env_overrides_with(&d, &|_| true, true, &ad),
            vec![
                "\"\u{2c73}inedebug\"",
                "\"DYLD_X\"",
                "system.reg (NUL byte)"
            ]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn guest_tracing_values_are_found() {
        let d = std::env::temp_dir().join(format!("steamlogin-reg-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("user.reg"), "[Environment] 1\n\"TEMP\"=\"x\"\n").unwrap();
        std::fs::write(d.join("system.reg"), "").unwrap();
        assert!(guest_env_overrides(&d, &|_| true, &Default::default()).is_empty());
        std::fs::write(
            d.join("user.reg"),
            "[Environment] 1\n  \"WineDebug\"=\"+key\"\n\"__CX_UNIX_VMMATE_NT_TRACE\"=\"/tmp\"\n",
        )
        .unwrap();
        assert_eq!(
            guest_env_overrides(&d, &|_| true, &Default::default()).len(),
            2
        );
        // A planted link instead of the file is not followed, and counts (fail closed).
        std::fs::write(d.join("elsewhere.reg"), "").unwrap();
        std::fs::remove_file(d.join("user.reg")).unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere.reg"), d.join("user.reg")).unwrap();
        let o = guest_env_overrides(&d, &|_| true, &Default::default());
        assert!(
            o.len() == 1 && o[0].starts_with("user.reg (unreadable"),
            "{o:?}"
        );
        // a guest DLL loaded into every process: any native override but vmmate's own profile
        // entries (short forms too), AppInit_DLLs, Wine variables in the Environment
        std::fs::remove_file(d.join("user.reg")).unwrap();
        std::fs::write(
            d.join("user.reg"),
            "[Software\\\\Wine\\\\DllOverrides] 1\n\"*user32\"=\"native,builtin\"\n\"explorer.exe\"=\"native\"\n\"gdi32\"=\"builtin\"\n\
             [Software\\\\Wine\\\\AppDefaults\\\\steam.exe\\\\DllOverrides] 1\n\"imm32.dll\"=\"native\"\n\
             [Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Windows] 1\n\"AppInit_DLLs\"=\"c:\\\\x.dll\"\n\
             [Other] 1\n\"user32\"=\"native\"\n\
             [Software\\\\Wine\\\\DllOverrides] 2\n\"msvcrt\"=\"n\"\n\"ws2_32\"=str(2):\"b,n\"\n\"services.exe\"=\"native\"\n\"mshtml\"=\"\"\n\
             [Environment] 1\n\"WINEDLLPATH\"=\"c:\\\\x\"\n\"DYLD_LIBRARY_PATH\"=\"/x\"\n\"WINEDLLOVERRIDES\"=\"user32=n\"\n\"TEMP\"=\"c:\\\\t\"\n",
        )
        .unwrap();
        let o = guest_env_overrides(&d, &|_| true, &Default::default());
        assert_eq!(
            o,
            vec![
                "\"*user32\"",
                "\"imm32.dll\"",
                "\"AppInit_DLLs\"",
                "\"msvcrt\"",
                "\"ws2_32\"",
                "\"WINEDLLPATH\"",
                "\"DYLD_LIBRARY_PATH\"",
                "\"WINEDLLOVERRIDES\""
            ],
            "{o:?}"
        );
        std::fs::write(
            d.join("user.reg"),
            "[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Windows] 1\n\"AppInit_DLLs\"=\"\"\n",
        )
        .unwrap();
        assert!(guest_env_overrides(&d, &|_| true, &Default::default()).is_empty());
        // vmmate's own native entries stand only while system32's program is the controller's
        // build for the environment's profile (`own_ok`); encoded values are not decoded: refused
        std::fs::write(
            d.join("user.reg"),
            "[Software\\\\Wine\\\\DllOverrides] 1\n\"services.exe\"=\"native\"\n\"wineboot.exe\"=\"native\"\n",
        )
        .unwrap();
        assert!(guest_env_overrides(&d, &|_| true, &Default::default()).is_empty());
        assert_eq!(
            guest_env_overrides(&d, &|exe| exe == "services.exe", &Default::default()),
            vec!["\"wineboot.exe\""]
        );
        std::fs::write(
            d.join("user.reg"),
            "[Software\\\\Wine\\\\DllOverrides] 1\n\"user32\"=hex(1):6e,00,00,00\n\"imm32\"=\"\\x6e\"\n\"gdi32\"=\"b\"\n\"services.exe\"=hex(1):6e,00\n\
             [Environment] 1\n\"WINEDLLOVERRIDES\"=hex(2):75,00\n\
             [Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Windows] 1\n\"AppInit_DLLs\"=hex(1):00,00\n",
        )
        .unwrap();
        assert_eq!(
            guest_env_overrides(&d, &|_| true, &Default::default()),
            vec![
                "\"user32\"",
                "\"imm32\"",
                "\"services.exe\"",
                "\"WINEDLLOVERRIDES\"",
                "\"AppInit_DLLs\""
            ]
        );
        // escaped key and value names: decoded as Wine decodes them (\x73 is `s`)
        std::fs::write(
            d.join("user.reg"),
            "[Software\\\\Wine\\\\DllOverride\\x73] 1\n\"user32\"=\"n\"\n[Environment] 1\n\"WINEDLL\\x0050ATH\"=\"c:\"\n\"TEMP\"=\"c:\\\\t\"\n",
        )
        .unwrap();
        assert_eq!(
            guest_env_overrides(&d, &|_| true, &Default::default()),
            vec!["\"user32\"", "\"WINEDLLPATH\""]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The scan reads user.reg as registry-text-scan.md sections 3 and 4 record Wine loading it
    /// (our probe), so a guest cannot write a file Wine loads with a native override the scan
    /// reads past.
    #[test]
    fn registry_scan_reads_lines_as_wine_does() {
        let d = std::env::temp_dir().join(format!("steamlogin-regwine-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let scan = |reg: &str| {
            std::fs::write(d.join("user.reg"), reg).unwrap();
            guest_env_overrides(&d, &|_| true, &Default::default())
        };
        const OV: &str = "WINE REGISTRY Version 2\r\n;; c\n\n#arch=win64\n[Software\\\\Wine\\\\DllOverrides] 1\n#time=1\n";
        // Wine's own files: header, comment, options, multi-line hex values elsewhere
        assert!(
            scan(&format!(
                "{OV}\"gdi32\"=\"builtin\"\n[Other] 1\n\"bin\"=hex:00,01,\\\n  02,03,\\\n  04\n\"user32\"=\"native\"\n"
            ))
            .is_empty()
        );
        // spaces (C isspace) on both sides of `=`: Wine loads the value
        for v in [
            "\"user32\" =\"native\"",
            "\"user32\"= \"native\"",
            "\"user32\" \t=\x0b\"n\"",
        ] {
            assert_eq!(scan(&format!("{OV}{v}\n")), vec!["\"user32\""], "{v}");
        }
        // a vertical tab or form feed before `[` is a C space: a new key there for Wine too
        assert!(scan(&format!("{OV}\x0b[Other] 1\n\"user32\"=\"native\"\n")).is_empty());
        assert!(scan(&format!("{OV}\x0c[Other] 1\n\"user32\"=\"native\"\n")).is_empty());
        // Unicode spaces are no C spaces: Wine ignores `NBSP[Other]` (DllOverrides stays the
        // key) and `NBSP"user32"=...`: the line counts, and the override after it is seen
        for sp in ['\u{a0}', '\u{2003}', '\u{3000}', '\u{85}', '\u{feff}'] {
            assert_eq!(
                scan(&format!("{OV}{sp}[Other] 1\n\"user32\"=\"native\"\n")),
                vec!["user.reg line 7 (unrecognised line)", "\"user32\""],
                "{sp:?}"
            );
            assert_eq!(
                scan(&format!("{OV}{sp}\"user32\"=\"native\"\n")),
                vec!["user.reg line 7 (unrecognised line)"],
                "{sp:?}"
            );
        }
        // any line that is not blank, a comment, a key, a value or an option
        for l in ["x", "!", "0a,0b", "=", "]"] {
            assert_eq!(
                scan(&format!("{OV}{l}\n")),
                vec!["user.reg line 7 (unrecognised line)"],
                "{l}"
            );
        }
        // malformed key and value lines
        assert_eq!(
            scan(&format!("{OV}[Other\n")),
            vec!["user.reg line 7 (malformed key)"]
        );
        for l in ["\"user32", "\"user32\" \"native\"", "@ \"native\""] {
            assert_eq!(
                scan(&format!("{OV}{l}\n")),
                vec!["user.reg line 7 (malformed value)"],
                "{l}"
            );
        }
        // the default value of an override key: like any other entry
        assert_eq!(scan(&format!("{OV}@=\"native\"\n")), vec!["@"]);
        assert_eq!(scan(&format!("{OV}@ = hex:6e,00\n")), vec!["@"]);
        assert!(scan(&format!("{OV}@=\"builtin\"\n")).is_empty());
        assert!(scan("[Other] 1\n@=\"native\"\n").is_empty());
        // a string ends at its closing quote (Wine ignores the rest); str:"" is a string too
        assert!(scan(&format!("{OV}\"user32\"=\"builtin\" ,native\"\n")).is_empty());
        assert_eq!(
            scan(&format!("{OV}\"user32\"=str:\"native\"\n")),
            vec!["\"user32\""]
        );
        // a key name: its last non-empty element (Wine skips a trailing `\`), compared as Wine
        // might (U+0130 lowercases to `i` there)
        assert_eq!(
            scan("[Software\\\\Wine\\\\DllOverrides\\\\] 1\n\"user32\"=\"native\"\n"),
            vec!["\"user32\""]
        );
        assert_eq!(
            scan("[Software\\\\Wine\\\\DLLOVERR\u{130}DES] 1\n\"user32\"=\"native\"\n"),
            vec!["\"user32\""]
        );
        assert_eq!(
            scan("[Environment] 1\n\"W\u{130}NEDEBUG\"=\"-all\"\n\"\u{212a}EEP\"=\"x\"\n"),
            vec!["\"W\u{130}NEDEBUG\""]
        );
        // an escaped `]` or `"` is no delimiter
        assert!(
            scan("[Software\\\\Wine\\\\DllOverrides\\]x] 1\n\"user32\"=\"native\"\n").is_empty()
        );
        assert_eq!(
            scan(&format!("{OV}\"user\\\"32\"=\"native\"\n")),
            vec!["\"user\"32\""]
        );
        // escapes decoded as Wine decodes them: hex (also a `\` separator), octal, others
        for k in [
            "Software\\\\Wine\\x005cDllOverrides",
            "Software\\\\Wine\\\\DllOverride\\163",
            "Software\\\\Wine\\\\DllOverride\\s",
            "Software\\\\Wine\\\\\\x44llOverrides",
        ] {
            assert_eq!(
                scan(&format!("[{k}] 1\n\"user32\"=\"native\"\n")),
                vec!["\"user32\""],
                "{k}"
            );
        }
        assert_eq!(
            scan(&format!("{OV}\"\\x75ser32\"=\"\\x006eative\"\n")),
            vec!["\"user32\""]
        );
        // a registry link: an override key linked to a key of another name (here one whose name
        // ends in a NUL, `\0` decoded as Wine does) would hide that key's values
        assert_eq!(
            scan(
                "[Software\\\\Wine\\\\DllOverrides] 1\n#link\n\"SymbolicLinkValue\"=\"\\\\Registry\\\\Machine\\\\Software\\\\E\"\n[Software\\\\E\\0] 1\n\"user32\"=\"native\"\n"
            ),
            vec![
                "user.reg line 2 (registry link)",
                "user.reg line 4 (control character in a key name)"
            ]
        );
        assert_eq!(
            scan("[Other] 1\n#link\n"),
            vec!["user.reg line 2 (registry link)"]
        );
        // in system.reg only on an override key (Wine's own Wow6432Node links are there)
        std::fs::write(
            d.join("system.reg"),
            "[Software\\\\Classes\\\\Wow6432Node\\\\CLSID] 1\n#link\n\"SymbolicLinkValue\"=hex(6):5c,00\n[Software\\\\Wine\\\\DllOverrides] 1\n#link\n",
        )
        .unwrap();
        assert_eq!(scan(""), vec!["system.reg line 5 (registry link)"]);
        std::fs::remove_file(d.join("system.reg")).unwrap();
        // load orders split at `,`, space and tab, as Wine's parse_load_order does
        for v in ["x n", "b n", "b\tn", " n"] {
            assert_eq!(
                scan(&format!("{OV}\"user32\"=\"{v}\"\n")),
                vec!["\"user32\""],
                "{v:?}"
            );
            assert!(
                tracing_var("WINEDLLOVERRIDES", &format!("user32={v}")),
                "{v:?}"
            );
        }
        assert!(scan(&format!("{OV}\"user32\"=\"b x\"\n")).is_empty());
        // a REG_EXPAND_SZ loader variable is expanded by Wine (`%Q%` = `user32=n`): counts
        assert_eq!(
            scan("[Environment] 1\n\"Q\"=\"user32=n\"\n\"WINEDLLOVERRIDES\"=str(2):\"%Q%\"\n"),
            vec!["\"WINEDLLOVERRIDES\""]
        );
        assert!(scan("[Environment] 1\n\"WINEDLLOVERRIDES\"=\"user32=b\"\n").is_empty());
        // `\x` takes up to 4 hex digits, as in Wine: `\x50A` is U+050A, no `P`
        assert!(scan("[Environment] 1\n\"WINEDLL\\x50ATH\"=\"c:\"\n").is_empty());
        // a control character in an override's value: counts; Wine's own escaped key names (the
        // emoji under Control Panel\International in every prefix) do not
        assert_eq!(
            scan(&format!("{OV}\"user32\"=\"builtin\\0native\"\n")),
            vec!["\"user32\""]
        );
        assert!(
            scan(
                "[Control Panel\\\\International\\\\\\xd83c\\xdf0e\\xd83c\\xdf0f] 1\n\"x\"=\"y\"\n"
            )
            .is_empty()
        );
        // continuation lines: Wine reads the line after `hex:..,\` as more of the value, so a key
        // there is no key for Wine (DllOverrides stays the key); refused, whichever way
        let hid = format!("{OV}\"x\"=hex(7):41,00,\\\n  [Other] 1\n\"user32\"=\"native\"\n");
        assert_eq!(
            scan(&hid),
            vec![
                "\"x\"",
                "user.reg line 8 (after a continued value)",
                "\"user32\""
            ]
        );
        // also after several continued lines, and after text following the `\`
        assert_eq!(
            scan("[Other] 1\n\"x\"=hex:00,\\ junk\n 01,\\\n\"user32\"=\"native\"\n"),
            vec!["user.reg line 4 (after a continued value)"]
        );
        // a `\` in a string value continues nothing
        assert!(scan("[Other] 1\n\"x\"=\"c:\\\\\"\n[Other2] 1\n").is_empty());
        // a NUL ends a C string early: the file counts
        assert_eq!(
            scan(&format!("{OV}\"gdi32\"=\"builtin\"\0\n")),
            vec!["user.reg (NUL byte)"]
        );
        // bytes that are not UTF-8 Wine drops from names and strings: the file counts
        std::fs::write(
            d.join("user.reg"),
            b"[Environment] 1\n\"WINE\xffDEBUG\"=\"+key\"\n",
        )
        .unwrap();
        assert_eq!(
            guest_env_overrides(&d, &|_| true, &Default::default()),
            vec!["user.reg (not UTF-8)"]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn accounts_and_field() {
        assert!(valid_account("player_42"));
        for bad in [
            "",
            "ab",
            "a b c",
            "a\"b\"c",
            "x".repeat(65).as_str(),
            "naïve",
        ] {
            assert!(!valid_account(bad), "{bad}");
        }
        assert_eq!(account_field([610, 320, 1310, 760]), (841, 461));
        // a dry run never presses Enter
        let r = login_records((1, 1), "a_b_c", &secret("x"), false).unwrap();
        assert!(
            !decode(r.as_bytes())
                .iter()
                .any(|i| matches!(i, Input::Key { vk: 0x0D, .. }))
        );
    }
}
