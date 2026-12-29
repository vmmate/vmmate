//! `vmmate-statusbar`: the menu-bar app.
//!
//!   vmmate-statusbar                 real backend (the `vmmate` binary next to this one, or
//!                                     VMMATE_BIN; data in VMMATE_HOME or ~/.vmmate)
//!   vmmate-statusbar --dev[=FLAGS]   fake backend in a private temp home, plus a "Dev" menu
//!                                     to jump to any state (FLAGS: see fake.rs)

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // A release build on an account with development data: one alert, then quit, before any data
    // folder is resolved or made.
    if let Some(why) = vmmate_brand::release_refusal(&vmmate_brand::user_home()) {
        eprintln!("vmmate-statusbar: {why}");
        #[cfg(target_os = "macos")]
        if args.first().map(String::as_str) != Some("--finish-update") {
            vmmate_statusbar::app::refuse(why);
        }
        return std::process::ExitCode::from(1);
    }
    // The update finisher (docs/designs/updater.md): started detached by the old app from its
    // backup copy after the swap; no UI. Waits for the old app to quit, opens the new one and
    // rolls back if it never starts.
    #[cfg(target_os = "macos")]
    if args.first().map(String::as_str) == Some("--finish-update") {
        let Some(journal) = args.get(1) else {
            return std::process::ExitCode::from(2);
        };
        let expected_txn = args.get(2).map(String::as_str);
        return match vmmate_update::install::finish(
            std::path::Path::new(journal),
            expected_txn,
            vmmate_update::Launch::Open,
            &vmmate_update::Timing::default(),
        ) {
            Ok(state) => {
                eprintln!("vmmate-statusbar: update finished: {state:?}");
                std::process::ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("vmmate-statusbar: update finisher: {e}");
                std::process::ExitCode::from(1)
            }
        };
    }
    let dev = args.iter().find_map(|a| {
        a.strip_prefix("--dev")
            .map(|rest| rest.trim_start_matches('=').to_string())
    });
    let mut capture_dir: Option<std::path::PathBuf> = None;
    let mut capture_icons: Option<std::path::PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        if let Some(d) = args[i].strip_prefix("--capture-dir=") {
            capture_dir = Some(std::path::PathBuf::from(d));
        } else if args[i] == "--capture-dir" && i + 1 < args.len() {
            i += 1;
            capture_dir = Some(std::path::PathBuf::from(&args[i]));
        } else if let Some(d) = args[i].strip_prefix("--capture-icons=") {
            capture_icons = Some(std::path::PathBuf::from(d));
        } else if args[i] == "--capture-icons" && i + 1 < args.len() {
            i += 1;
            capture_icons = Some(std::path::PathBuf::from(&args[i]));
        }
        i += 1;
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: vmmate-statusbar [--dev[=rosetta,disk,selftest-fail,download-fail,fast,capture]] [--capture-dir=<DIR>] [--capture-icons=<DIR>]"
        );
        return std::process::ExitCode::SUCCESS;
    }
    let capture_flag = dev
        .as_deref()
        .is_some_and(|f| vmmate_statusbar::fake::Scenario::parse(f).capture);
    if (capture_dir.is_some() || capture_icons.is_some()) && dev.is_none() {
        eprintln!("vmmate-statusbar: --capture-dir/--capture-icons require --dev=capture");
        return std::process::ExitCode::from(1);
    }
    if (capture_flag || capture_dir.is_some()) && !cfg!(debug_assertions) {
        eprintln!("vmmate-statusbar: this build has no capture mode");
        return std::process::ExitCode::from(1);
    }
    if capture_flag || (dev.is_some() && capture_dir.is_some()) {
        let Some(dir) = capture_dir.filter(|d| !d.as_os_str().is_empty()) else {
            eprintln!("vmmate-statusbar: --dev=capture requires --capture-dir=<DIR>");
            return std::process::ExitCode::from(1);
        };
        let icons = capture_icons.filter(|d| !d.as_os_str().is_empty());
        return run_capture(dir, icons);
    }
    // Opened from a disk image, AppTranslocation, or external volume: one alert, then quit,
    // before any data folder is resolved or made.
    #[cfg(target_os = "macos")]
    if dev.is_none()
        && let Ok(exe) = std::env::current_exe()
        && vmmate_statusbar::data::must_move(
            &exe,
            &vmmate_brand::user_home(),
            vmmate_statusbar::data::mount_point,
        )
    {
        eprintln!("vmmate-statusbar: move VMMate to Applications before opening it");
        vmmate_statusbar::app::ask_to_move();
        return std::process::ExitCode::from(1);
    }
    run(dev)
}

#[cfg(target_os = "macos")]
fn run(dev: Option<String>) -> std::process::ExitCode {
    vmmate_statusbar::app::run(dev);
    std::process::ExitCode::SUCCESS
}

#[cfg(not(target_os = "macos"))]
fn run(_dev: Option<String>) -> std::process::ExitCode {
    eprintln!("vmmate-statusbar runs on macOS (Apple Silicon) only");
    std::process::ExitCode::from(2)
}

#[cfg(target_os = "macos")]
fn run_capture(
    dir: std::path::PathBuf,
    icons_dir: Option<std::path::PathBuf>,
) -> std::process::ExitCode {
    match vmmate_statusbar::app::run_capture(dir, icons_dir) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vmmate-statusbar: capture: {e}");
            std::process::ExitCode::from(1)
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn run_capture(
    _dir: std::path::PathBuf,
    _icons_dir: Option<std::path::PathBuf>,
) -> std::process::ExitCode {
    eprintln!("vmmate-statusbar runs on macOS (Apple Silicon) only");
    std::process::ExitCode::from(2)
}
