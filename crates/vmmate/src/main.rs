//! The vmmate CLI (`vmmate`).
//! `vmmate mcp` serves agents over stdio; `vmmate call` runs the same tools from a shell.

/// Write a line to stderr, ignoring I/O errors (such as EPIPE when the MCP client closed its
/// stderr pipe). With `panic = "abort"`, std's `eprintln!` would abort the controller before it
/// can stop live environments.
#[allow(
    unused_macros,
    reason = "shadows std::eprintln! across main.rs so broken stdio never aborts"
)]
macro_rules! eprintln {
    () => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr());
    }};
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

/// Write a line to stdout, ignoring I/O errors (such as EPIPE when the reader has gone).
#[allow(
    unused_macros,
    reason = "shadows std::println! across main.rs so broken stdio never aborts"
)]
macro_rules! println {
    () => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stdout());
    }};
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stdout(), $($arg)*);
    }};
}

/// Write to stderr without a trailing newline, ignoring I/O errors.
#[allow(
    unused_macros,
    reason = "shadows std::eprint! across main.rs so broken stdio never aborts"
)]
macro_rules! eprint {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::write!(::std::io::stderr(), $($arg)*);
    }};
}

/// Write to stdout without a trailing newline, ignoring I/O errors.
#[allow(
    unused_macros,
    reason = "shadows std::print! across main.rs so broken stdio never aborts"
)]
macro_rules! print {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::write!(::std::io::stdout(), $($arg)*);
    }};
}

use std::io::{BufReader, Write};
use std::process::ExitCode;

use vmmate::mcp;
use vmmate::runtime::Runtime;

const USAGE: &str = "\
vmmate: agent-first Windows app runtime for Apple Silicon

USAGE:
  vmmate mcp [--tools core|all]   Serve MCP over stdio (add with: claude mcp add --scope user vmmate -- vmmate mcp)
  vmmate agents [add|show|remove <agent>]
                                  Connect Claude Code, Codex, Cursor, VS Code and others to VMMate
  vmmate selftest                 Run the sandbox probe matrix
  vmmate tools [--core]           Print the tool catalogue (JSON)
  vmmate profile <env>            Print the sandbox profile an environment runs under
  vmmate call <tool> [json-args]  Run one tool and print its JSON result (through the resident
                                  controller, started on first use: warm sessions, apps that stay)
  vmmate controller status|stop [--force]
                                  The resident controller of the data folder (stop --force also
                                  stops its live apps)
  vmmate recipe run <recipe> --file <f> --field <name> --value <n> [--session <id>] [--json]
                                  Replay a recipe on a copy of a file and verify it
  vmmate recipe inspect|check <recipe> [--file <f>]
  vmmate share list|source add <path> [--outputs]|approve <req>|deny <req>|revoke <id>
                                  Mac folders agents' install/recipe_run may read (agents only ask)
  vmmate apps install <file> [--base <b>] [--json]
                                  Install a Windows app from its installer (.exe/.msi, its windows
                                  open on this Mac) or set up a program (.exe) as it is
  vmmate apps add-base <base> [--json]
                                  List the programs of a base as installed apps (appears in the
                                  menu after VMMate is reopened)
  vmmate setup windows [--base <b>]            First launch: engine, Windows base, warm-up, self-test
  vmmate base-identity <base> keep|per-env
                                  Environments forked from <base> keep the base's machine identity
                                  (keep) or get their own (per-env, the default); not an MCP tool
  vmmate base-move <base> <data root>|internal [--delete-source]
                                  Copy a base onto a data root (VMMATE_DATA_ROOTS) or back, verify
                                  it file by file, then switch its mapping; not an MCP tool
  vmmate nocrash -- <cmd> [args]  Run a command (a direct `wine` run) with VMMate's host crash
                                  handler: crashes reported to $WINEPREFIX or logs/host-crashes,
                                  no macOS crash dialog or .ips
  vmmate diagnostics [--json] preview|save
                                  What support needs (versions, crash reports, logs; redacted), shown
                                  or saved to <data folder>/diagnostics as a folder and .zip; never uploaded
  vmmate home                     Print the data folder in use
  vmmate --version

ENV:
  VMMATE_HOME            data folder (default ~/.vmmate)
  VMMATE_CALL_FORWARD    0: `call` runs in-process, never through the resident controller
  VMMATE_CONTROLLER_IDLE_S  seconds the resident controller stays with nothing to do (default 300)
  VMMATE_ENGINE          openwine (default) | winehq (comparison only)
  VMMATE_WINE_APP        Wine .app bundle (default: the engine in vmmate.app, else <data folder>/engines/wine-arm64x-wow-ref1, else wine-arm64x-wow-dev)
  VMMATE_HELPER_X86/X64  paths to vmmate-helper.exe builds";

fn open() -> Result<Runtime, vmmate::error::Error> {
    // This binary can be an environment host (`envhost`): let launches use it.
    if let Ok(exe) = std::env::current_exe() {
        vmmate::envhost::enable(exe);
    }
    // The vmmate binary itself: its self-test requires the probe program (fail closed).
    vmmate::policy::mark_controller_binary();
    let home = vmmate::default_home();
    let engine = vmmate::engine_from_env(&home);
    Runtime::open(home, engine, vmmate::find_helpers())
}

/// How long a signalled `mcp` controller may spend stopping its environments before it exits
/// anyway (a caller such as compat.Session waits 45 s after its SIGTERM before SIGKILL).
const SIGNAL_STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(40);

/// `vmmate mcp` over stdio, with its termination signals (blocked by the caller before any thread
/// started) taken by one thread: the first stops every environment the controller uses
/// (`Runtime::shutdown_now`) and ends the process; a second, or the time limit, ends it at once.
/// When stdin closes first, that thread is woken and returns, and the runtime's Drop runs as
/// before (hyg2, 2026-11-02: the default action left a call's processes running for 22 h).
fn mcp_serve(rt: &Runtime, signals: libc::sigset_t) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let done = AtomicBool::new(false);
    let waiter = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        sc.spawn(|| {
            // SAFETY: this thread's own id.
            waiter.store(unsafe { libc::pthread_self() } as usize, Ordering::SeqCst);
            let mut sig = 0;
            // SAFETY: the set holds the signals the caller blocked.
            unsafe { libc::sigwait(&signals, &mut sig) };
            if done.load(Ordering::SeqCst) {
                return; // stdin closed: the normal exit
            }
            eprintln!("vmmate mcp: signal {sig}: stopping the environments in use, then exiting");
            std::thread::spawn(move || {
                let mut again = 0;
                // SAFETY: as above; _exit ends the process at once.
                unsafe {
                    libc::sigwait(&signals, &mut again);
                    // a sweep in flight holds processes stopped: they go first (sweep1)
                    vmmate::run::release_held_stops();
                    libc::_exit(128 + again);
                }
            });
            std::thread::spawn(move || {
                std::thread::sleep(SIGNAL_STOP_LIMIT);
                eprintln!("vmmate mcp: stop took over {SIGNAL_STOP_LIMIT:?}, exiting now");
                vmmate::run::release_held_stops();
                // SAFETY: ends the process at once.
                unsafe { libc::_exit(128 + sig) };
            });
            rt.shutdown_now();
            // a call still in flight may be mid-sweep: what it holds stopped goes too
            vmmate::run::release_held_stops();
            // SAFETY: ends the process at once: calls still in flight answer nobody.
            unsafe { libc::_exit(128 + sig) };
        });
        let stdin = std::io::stdin();
        let r = mcp::serve(rt, BufReader::new(stdin.lock()), std::io::stdout());
        done.store(true, Ordering::SeqCst);
        // wake the signal thread (it may not have stored its id yet: wait for it)
        let t = loop {
            let t = waiter.load(Ordering::SeqCst);
            if t != 0 {
                break t;
            }
            std::thread::yield_now();
        };
        // SAFETY: the scoped thread is alive until it returns, which needs this signal (or a
        // real one); SIGTERM is blocked everywhere, so sigwait there takes it.
        unsafe { libc::pthread_kill(t as libc::pthread_t, libc::SIGTERM) };
        r
    })
}

/// `vmmate --version` / `-V` as the first argument prints the build's own constant and exits
/// before any data folder check or release refusal (RC-2: the updater's health check runs it
/// even on a development account). Inspects only argv[1] losslessly so non-UTF-8 arguments never
/// panic before `release_refusal`.
fn early_version(first_arg: Option<&std::ffi::OsStr>) -> bool {
    matches!(
        first_arg.and_then(std::ffi::OsStr::to_str),
        Some("--version" | "-V")
    )
}

fn main() -> ExitCode {
    // the helper signature gate's mode, from the running image, before anything else runs
    vmmate::helpersig::init();
    if early_version(std::env::args_os().nth(1).as_deref()) {
        let ver = vmmate_update::version::current_short_or(env!("CARGO_PKG_VERSION"));
        println!("vmmate {ver}");
        return ExitCode::SUCCESS;
    }
    // a release build on an account with development data refuses before any data folder is
    // resolved or made
    if let Some(why) = vmmate_brand::release_refusal(&vmmate_brand::user_home()) {
        eprintln!("vmmate: {why}");
        return ExitCode::from(1);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `panic = "abort"` runs no destructor: a panic mid-sweep would leave the processes the sweep
    // holds stopped for good (sweep1). The hook kills them (each was about to be killed) first.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        vmmate::run::release_held_stops();
        default_hook(info)
    }));
    // A launcher's `apps open`: the controller environment the menu-bar app saved replaces this
    // one (the launcher carries no values), before anything reads it.
    if args.first().map(String::as_str) == Some("apps")
        && args.get(1).map(String::as_str) == Some("open")
    {
        // SAFETY: first statements of main, no other thread exists yet.
        if let Err(e) = unsafe { vmmate::apps::apply_launch_env(&args[2..]) } {
            eprintln!("vmmate apps: {e} (open VMMate from the menu bar once)");
            return ExitCode::from(1);
        }
    }
    // The agent host's secrets (CAPY_API_KEY, *_TOKEN, ...) leave this process before
    // anything reads the environment, so no child (mcp, helpers, Wine, Windows apps) inherits one.
    // SAFETY: no other thread exists yet.
    unsafe { vmmate_envscrub::scrub_process_env() };
    // Read the test-only agent-internet switch once and scrub it from this process's environment
    // so no child process or environment can inherit it.
    // SAFETY: no other thread exists yet.
    let agent_internet_test = unsafe { vmmate::runtime::init_agent_internet_test() };
    // A loosened privacy setting is said out loud (not inside the sandbox: probes and the
    // environment host get the child environment, which never carries them).
    if args.first().map(String::as_str) != Some(vmmate::policy::PROBE_ARG) {
        for w in vmmate::policy::startup_warnings() {
            eprintln!("vmmate: warning: {w}");
        }
    }
    match args.first().map(String::as_str) {
        // The resident controller `vmmate call` forwards to (ctl.rs); not for users. Its
        // termination signals are blocked before any thread starts (one thread takes them).
        Some(vmmate::ctl::SERVE_ARG) => {
            let signals = vmmate::ctl::block_termination_signals();
            ExitCode::from(vmmate::ctl::serve_main(signals, open) as u8)
        }
        // The self-test's in-sandbox probe program (policy::run_selftest); not for users.
        Some(vmmate::policy::PROBE_ARG) => {
            ExitCode::from(vmmate::policy::sandbox_probe(&args[1..]) as u8)
        }
        // The environment host (runs inside an environment's sandbox); not for users.
        // The Steam environment's egress proxy (egress.rs), started by the controller; not for users.
        Some(vmmate::egress::PROXY_ARG) => {
            ExitCode::from(vmmate::egress::proxy_main(&args[1..]) as u8)
        }
        // An environment's file dialog broker (filedialogs.rs), started by the controller; not for users.
        Some(vmmate::filedialogs::BROKER_ARG) => {
            ExitCode::from(vmmate::filedialogs::broker_main(&args[1..]) as u8)
        }
        Some(vmmate::envhost::HOST_ARG) => ExitCode::from(vmmate::envhost::host_main() as u8),
        // An environment's URL broker (urlbroker.rs), started by the controller; not for users.
        Some(vmmate::urlbroker::BROKER_ARG) => {
            ExitCode::from(vmmate::urlbroker::broker_main(&args[1..]) as u8)
        }
        Some("mcp") => {
            let cli_tools: Option<&str> = match args.get(1..) {
                None | Some([]) => None,
                Some([flag, val]) if flag == "--tools" => Some(val.as_str()),
                Some([single]) => match single.strip_prefix("--tools=") {
                    Some(val) => Some(val),
                    None => {
                        eprintln!("usage: vmmate mcp [--tools core|all]");
                        return ExitCode::from(2);
                    }
                },
                _ => {
                    eprintln!("usage: vmmate mcp [--tools core|all]");
                    return ExitCode::from(2);
                }
            };
            if let Err(e) = vmmate::toolset::init_mode(cli_tools) {
                eprintln!("vmmate mcp: {e}");
                return ExitCode::from(2);
            }
            // Termination signals are blocked before any thread starts; one thread takes them
            // and stops the environments in use before the process ends (`mcp_serve`).
            let signals = vmmate::ctl::block_termination_signals();
            let rt = match open() {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("vmmate: {e}");
                    return ExitCode::from(1);
                }
            };
            // An agent is on the other end: Mac paths it names are read only inside the hand-in
            // folder or sources the user shared (docs/designs/mac-file-grants.md).
            rt.serve_agent();
            if agent_internet_test {
                eprintln!(
                    "vmmate mcp: VMMATE_AGENT_INTERNET_TEST=1 is on: agent environments may use the internet without asking the person"
                );
            }
            rt.prewarm();
            match mcp_serve(&rt, signals) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("vmmate: stdio error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Some("recipe") => ExitCode::from(vmmate::recipe::cli(&args[1..], open)),
        // Connect VMMate to the coding agents on this Mac (agents.rs): the person's command.
        Some("agents") => ExitCode::from(vmmate::agents::cli(&args[1..])),
        Some("share") => ExitCode::from(vmmate::grants::cli(&vmmate::default_home(), &args[1..])),
        Some("setup") => ExitCode::from(vmmate::setup::cli(&args[1..], open)),
        Some("apps") => ExitCode::from(vmmate::apps::cli(&args[1..], open)),
        Some("macsteam") => ExitCode::from(vmmate::macsteam::cli(&args[1..])),
        Some("store") => ExitCode::from(vmmate::store::cli(&args[1..], open)),
        Some("tools") => {
            let all = match args.get(1..) {
                None | Some([]) => true,
                Some([flag]) if flag == "--core" => false,
                _ => {
                    eprintln!("usage: vmmate tools [--core]");
                    return ExitCode::from(2);
                }
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&vmmate::toolset::listed(all)).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        Some("selftest") => run_tool("selftest", "{}"),
        Some("profile") => match (args.get(1), open()) {
            (Some(id), Ok(rt)) => match rt.profile(id) {
                Ok(p) => {
                    print!("{p}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("vmmate: {e}");
                    ExitCode::from(1)
                }
            },
            (None, _) => {
                eprintln!("{USAGE}");
                ExitCode::from(2)
            }
            (_, Err(e)) => {
                eprintln!("vmmate: {e}");
                ExitCode::from(1)
            }
        },
        Some("call") => match args.get(1) {
            Some(tool) => {
                let raw = args.get(2).map(String::as_str).unwrap_or("{}");
                // the person's relative paths are theirs: absolute before forwarding
                let fixed = serde_json::from_str::<serde_json::Value>(raw)
                    .ok()
                    .map(|mut v| {
                        vmmate::grants::absolutize_call_args(tool, &mut v);
                        v.to_string()
                    });
                let json_args = fixed.as_deref().unwrap_or(raw);
                // Through the resident controller when it can (warm sessions, launched apps that
                // stay); anything wrong before the call is sent runs it here, as before.
                if let Ok(a) = serde_json::from_str::<serde_json::Value>(json_args)
                    && let vmmate::ctl::Forward::Done(code) =
                        vmmate::ctl::forward(&vmmate::default_home(), tool, &a)
                {
                    return ExitCode::from(code);
                }
                run_tool(tool, json_args)
            }
            None => {
                eprintln!("{USAGE}");
                ExitCode::from(2)
            }
        },
        Some("controller") => match args.get(1).map(String::as_str) {
            Some(what @ ("status" | "stop")) => {
                let force = args.iter().any(|a| a == "--force");
                ExitCode::from(vmmate::ctl::control(&vmmate::default_home(), what, force) as u8)
            }
            _ => {
                eprintln!("{USAGE}");
                ExitCode::from(2)
            }
        },
        // The one environment steam_login may type into (steamlogin.rs); not an MCP tool.
        // Developer builds only (feature `steam-login`).
        #[cfg(feature = "steam-login")]
        Some("steam-designate") => match (args.get(1), open()) {
            (Some(id), Ok(rt)) => match vmmate::steamlogin::designate(&rt, id) {
                Ok(v) => {
                    println!("{v}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("vmmate: {e}");
                    ExitCode::from(1)
                }
            },
            (None, _) => {
                eprintln!("usage: vmmate steam-designate <env>");
                ExitCode::from(2)
            }
            (_, Err(e)) => {
                eprintln!("vmmate: {e}");
                ExitCode::from(1)
            }
        },
        // Whether a base's forks keep its identity (hostid.rs): the person's step, not an MCP tool.
        Some("base-identity") => match (args.get(1), args.get(2), args.len(), open()) {
            (Some(base), Some(mode), 3, Ok(rt)) => match rt.set_base_identity(base, mode) {
                Ok(v) => {
                    println!("{v}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("vmmate: {e}");
                    ExitCode::from(1)
                }
            },
            (Some(_), Some(_), 3, Err(e)) => {
                eprintln!("vmmate: {e}");
                ExitCode::from(1)
            }
            _ => {
                eprintln!("usage: vmmate base-identity <base> keep|per-env");
                ExitCode::from(2)
            }
        },
        // Move a base onto a data root or back (dataroots.rs, VMMATE_DATA_ROOTS): a person's step.
        Some("base-move") => {
            let delete = args.iter().any(|a| a == "--delete-source");
            let pos: Vec<&String> = args[1..].iter().filter(|a| !a.starts_with("--")).collect();
            let known = args[1..]
                .iter()
                .all(|a| !a.starts_with("--") || a == "--delete-source");
            match (pos.as_slice(), known) {
                ([base, to], true) => match open().and_then(|rt| rt.base_move(base, to, delete)) {
                    Ok(v) => {
                        println!("{v}");
                        ExitCode::SUCCESS
                    }
                    Err(e) => {
                        eprintln!("vmmate: {e}");
                        ExitCode::from(1)
                    }
                },
                _ => {
                    eprintln!(
                        "usage: vmmate base-move <base> <data root>|internal [--delete-source]"
                    );
                    ExitCode::from(2)
                }
            }
        }
        Some("nocrash") => ExitCode::from(vmmate::hostcrash::nocrash_main(&args[1..]) as u8),
        Some("home") => {
            println!("{}", vmmate::default_home().display());
            ExitCode::SUCCESS
        }
        Some("diagnostics") => {
            ExitCode::from(vmmate::diag::cli(&vmmate::default_home(), &args[1..]))
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run_tool(tool: &str, json_args: &str) -> ExitCode {
    let args: serde_json::Value = match serde_json::from_str(json_args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("vmmate: arguments are not JSON: {e}");
            return ExitCode::from(2);
        }
    };
    let rt = match open() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{}", serde_json::json!({"error": mcp::error_json(&e)}));
            return ExitCode::from(1);
        }
    };
    let (value, code) = match mcp::dispatch(&rt, tool, &args) {
        Ok(o) => {
            let mut v = o.json;
            if let Some(png) = o.image_png {
                let path = std::env::temp_dir()
                    .join(format!("vmmate-screenshot-{}.png", vmmate::run::now_ms()));
                if std::fs::write(&path, png).is_ok() {
                    v["png_path"] = serde_json::json!(path);
                }
            }
            (v, ExitCode::SUCCESS)
        }
        Err(e) => (
            serde_json::json!({"error": mcp::error_json(&e)}),
            ExitCode::from(1),
        ),
    };
    let mut out = std::io::stdout().lock();
    let _ = writeln!(
        out,
        "{}",
        serde_json::to_string_pretty(&value).unwrap_or_default()
    );
    code
}

#[cfg(test)]
mod tests {
    /// The CLI help is for users (rc6 QA M1): no developer-only command, nothing written for the
    /// people building vmmate.
    #[test]
    fn help_is_for_users() {
        let h = super::USAGE.to_lowercase();
        for needle in [
            "steam",
            "founder",
            "keychain",
            "oleg",
            "kozkoz",
            " lane",
            "knowledge",
            "batch ",
            "crossover",
        ] {
            assert!(!h.contains(needle), "CLI help mentions {needle:?}");
        }
    }

    #[test]
    fn early_version_matches_only_first_arg() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        assert!(super::early_version(Some(OsStr::new("--version"))));
        assert!(super::early_version(Some(OsStr::new("-V"))));
        assert!(!super::early_version(None));
        assert!(!super::early_version(Some(OsStr::new("home"))));
        assert!(!super::early_version(Some(OsStr::new("--Version"))));
        assert!(!super::early_version(Some(OsStr::new("-v"))));
        assert!(!super::early_version(Some(OsStr::from_bytes(b"\xff"))));
    }
}
