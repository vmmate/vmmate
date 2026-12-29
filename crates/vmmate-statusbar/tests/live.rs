//! First launch driven end to end against the real `vmmate` CLI (the adapter,
//! `cli::CliBackend`), as the AppKit shell drives it: preflight → `vmmate setup windows` →
//! `Setup::Ready`.
//!
//! Live: runs only with `VMMATE_LIVE=1`, with the engine (`VMMATE_WINE_APP`), the Windows
//! base present, and a release `vmmate` (`VMMATE_BIN`, default `target/release/vmmate`).
//! Skips otherwise.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use vmmate_statusbar::backend::Backend;
use vmmate_statusbar::cli::{CliBackend, Config};
use vmmate_statusbar::drive::{Headless, Script};
use vmmate_statusbar::model::{App, Msg, Setup};
use vmmate_statusbar::prefs::Prefs;

fn setup() -> Option<Config> {
    if std::env::var("VMMATE_LIVE").as_deref() != Ok("1") {
        eprintln!("live: skipped (VMMATE_LIVE=1)");
        return None;
    }
    let mut cfg = Config::from_env();
    if std::env::var_os("VMMATE_BIN").is_none() {
        cfg.bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/vmmate");
    }
    for need in [
        cfg.bin.clone(),
        cfg.home.join("bases").join(&cfg.windows_base),
    ] {
        if !need.exists() {
            eprintln!("live: skipped ({} missing)", need.display());
            return None;
        }
    }
    Some(cfg)
}

#[test]
fn the_app_drives_the_real_cli_end_to_end() {
    let Some(cfg) = setup() else { return };
    let backend: Arc<dyn Backend> = Arc::new(CliBackend::new(cfg));
    let app = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            ..Prefs::default()
        },
        &backend.cli_path(),
        '.',
        0,
    );
    let mut h = Headless::new(app, backend);

    // First launch through `vmmate setup windows`, straight to Ready.
    h.send(Msg::Launched);
    assert!(
        h.run(&mut Script::default(), Duration::from_secs(300), |a| a
            .setup
            == Setup::Ready),
        "setup ended in {:?}",
        h.app.setup
    );
}
