//! Windows Open and Save dialogs through the Mac panel
//! (docs/designs/file-dialogs.md), default off: `VMMATE_FILE_DIALOGS=1` installs the comdlg32 set
//! (`rustmods`) and starts one broker per environment (`vmmate __file-dialogs`, outside every
//! sandbox, without the launcher's privacy rights). The broker answers the guest's requests in the
//! mailbox `C:\ProgramData\vmmate\filedialogs`, shows the panel through the helper
//! `vmmate-filepanel`, and hands the app a copy of the picked file in its profile
//! (`Mac Files\<id>\<name>`). Without the switch, without the helper, or with the broker gone, the
//! comdlg32 module declines and Wine's dialog runs as before.
//!
//! Lifetime as the egress broker's (`egress::take_broker_lock` and friends, in
//! `<home>/filedialogs/<env>`): one per environment, a stop request naming its nonce, and an end
//! of its own when the environment or its wineserver's socket is gone (it never connects to that
//! socket: a connection would count as a client and keep the server alive).

pub mod broker;
pub mod panel;
pub mod rules;
pub mod store;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::egress;
use crate::error::{Error, Result};

/// The broker's hidden command.
pub const BROKER_ARG: &str = "__file-dialogs";
/// The product switch (`VMMATE_FILE_DIALOGS`): the set's and the broker's.
pub const SWITCH: &str = "FILE_DIALOGS";
/// Engine tests' panel answers (builds with the `file-dialogs-script` feature only).
pub const SCRIPT_ENV: &str = "VMMATE_FILE_DIALOGS_SCRIPT";

/// The broker's own directory (no guest can write it).
pub fn broker_dir(home: &Path, env_id: &str) -> PathBuf {
    home.join("filedialogs").join(env_id)
}

/// The wineserver's socket in its server directory.
fn server_socket(server_dir: &Path) -> PathBuf {
    server_dir.join("socket")
}

/// With the switch on: make sure the environment's broker runs. Without the panel helper next
/// to the controller nothing starts (the guest then finds no heartbeat and uses Wine's dialog).
pub fn ensure_broker(home: &Path, env_id: &str, env_dir: &Path, server_dir: &Path) -> Result<()> {
    if !crate::rustmods::switch_wanted(SWITCH) {
        return Ok(());
    }
    let dir = broker_dir(home, env_id);
    std::fs::create_dir_all(&dir).map_err(|e| Error::io_path("create", &dir, e))?;
    let socket = server_socket(server_dir);
    if egress::broker_state(&dir) == egress::BrokerState::Running {
        // the same server directory: it serves; another (an env_reset re-cloned the prefix):
        // it is asked to stop and a new one starts
        if egress::broker_record(&dir).is_none_or(|(_, s)| s == socket) {
            return Ok(());
        }
        egress::stop_broker(&dir, Duration::from_secs(5));
    }
    let Some(helper) = panel::helper_exe() else {
        static NOTED: std::sync::Once = std::sync::Once::new();
        NOTED.call_once(|| {
            eprintln!(
                "vmmate: VMMATE_FILE_DIALOGS=1 but vmmate-filepanel is not next to the controller: Windows apps keep Wine's file dialogs"
            );
        });
        return Ok(());
    };
    let exe = crate::envhost::host_exe().ok_or_else(|| {
        Error::InvalidArgument(
            "file dialogs need the vmmate binary (their broker is `vmmate __file-dialogs`)".into(),
        )
    })?;
    let exe = crate::envhost::install_copy(home, exe)?;
    let err_path = dir.join("broker.err");
    let err =
        std::fs::File::create(&err_path).map_err(|e| Error::io_path("create", &err_path, e))?;
    #[allow(
        clippy::disallowed_methods,
        reason = "the controller's own file dialog broker, outside every sandbox by design (file-dialogs.md); no guest input on its command line"
    )]
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg(BROKER_ARG)
        .arg("--home")
        .arg(home)
        .arg("--env")
        .arg(env_id)
        .arg("--env-dir")
        .arg(crate::policy::real_path(env_dir))
        .arg("--server-socket")
        .arg(&socket)
        .arg("--panel")
        .arg(&helper)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(err);
    // a new session and no privacy rights of the launcher: it reads guest input
    let argv = crate::policy::command_argv(&cmd);
    crate::policy::disclaim_exec(&mut cmd, &exe, &argv, &crate::policy::inherited_env(), true);
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::io_path("start file dialog broker", &exe, e))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Ask the environment's broker to stop (env_reset, env_destroy, snapshot restore) and wait,
/// bounded, until it has: it writes back what changed while the prefix is still the one its
/// copies are in (the caller deletes or re-clones it next; a broker still writing after the
/// wait finds another directory there and writes nothing more).
pub fn stop(home: &Path, env_id: &str) {
    egress::stop_broker(&broker_dir(home, env_id), STOP_WAIT);
}

/// How long [`stop`] waits.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// Exit status of a broker that found another one running for its environment.
pub const EXIT_ANOTHER: i32 = egress::EXIT_ANOTHER;

struct Args {
    home: PathBuf,
    env: String,
    env_dir: PathBuf,
    server_socket: PathBuf,
    panel: PathBuf,
}

fn parse(args: &[String]) -> Option<Args> {
    let mut it = args.iter();
    let (mut home, mut env, mut env_dir, mut sock, mut panel) = (None, None, None, None, None);
    while let Some(k) = it.next() {
        let v = it.next()?;
        match k.as_str() {
            "--home" => home = Some(PathBuf::from(v)),
            "--env" => env = Some(v.clone()),
            "--env-dir" => env_dir = Some(PathBuf::from(v)),
            "--server-socket" => sock = Some(PathBuf::from(v)),
            "--panel" => panel = Some(PathBuf::from(v)),
            _ => return None,
        }
    }
    let env = env.filter(|e| crate::grants::valid_env_id(e))?;
    Some(Args {
        home: home?,
        env,
        env_dir: env_dir?,
        server_socket: sock?,
        panel: panel?,
    })
}

/// `vmmate __file-dialogs`: the broker.
pub fn broker_main(args: &[String]) -> i32 {
    let Some(a) = parse(args) else {
        eprintln!(
            "usage: vmmate {BROKER_ARG} --home <dir> --env <id> --env-dir <dir> --server-socket <path> --panel <exe>"
        );
        return 2;
    };
    match serve(&a) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("vmmate {BROKER_ARG}: {e}");
            1
        }
    }
}

fn serve(a: &Args) -> std::io::Result<i32> {
    let dir = broker_dir(&a.home, &a.env);
    std::fs::create_dir_all(&dir)?;
    let Some(_lock) = egress::take_broker_lock(&dir)? else {
        return Ok(EXIT_ANOTHER);
    };
    egress::write_broker_state(&dir, "running");
    let nonce = egress::broker_started(&dir, &a.server_socket)?;
    let cfg = broker::Config {
        env_id: a.env.clone(),
        env_dir: crate::policy::real_path(&a.env_dir),
        homes: crate::grants::Homes::current(&a.home),
        store: crate::grants::Store::new(&a.home),
        log: Some(dir.join("broker.jsonl")),
        stage: dir.join("stage"),
    };
    #[cfg(feature = "file-dialogs-script")]
    if let Some(p) = std::env::var_os(SCRIPT_ENV) {
        let panel = panel::Scripted::from_file(Path::new(&p))?;
        return Ok(run(broker::Broker::new(cfg, panel), a, &dir, &nonce));
    }
    let panel = panel::HelperPanel::new(
        a.panel.clone(),
        dir.join("panel.err"),
        Some((dir.clone(), nonce.clone())),
    );
    Ok(run(broker::Broker::new(cfg, panel), a, &dir, &nonce))
}

fn run<P: panel::Panel>(mut b: broker::Broker<P>, a: &Args, dir: &Path, nonce: &str) -> i32 {
    let env_dir = crate::policy::real_path(&a.env_dir);
    let _ = b.prepare();
    let _ = broker::Broker::<P>::beat(&env_dir);
    // the heartbeat runs beside the loop: a panel holds the loop for as long as the person takes
    let done = Arc::new(AtomicBool::new(false));
    let beat = {
        let (done, env_dir) = (done.clone(), env_dir.clone());
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !done.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                n += 1;
                if n.is_multiple_of(vmmate_filewire::HEARTBEAT_S * 2) {
                    let _ = broker::Broker::<P>::beat(&env_dir);
                }
            }
        })
    };
    b.start();
    let (mut seen, mut absent, mut ticks) = (false, 0u32, 0u64);
    let mut last = Instant::now();
    let reason = loop {
        std::thread::sleep(Duration::from_millis(200));
        let now = Instant::now();
        b.poll(now);
        if now.duration_since(last) < Duration::from_secs(1) {
            continue;
        }
        last = now;
        ticks += 1;
        b.revocations();
        b.sync(now, false);
        if egress::stop_requested(dir, nonce) {
            break "the controller asked it to stop";
        }
        if ticks % 15 != 0 {
            continue;
        }
        if !env_dir.is_dir() {
            break "environment gone";
        }
        if a.server_socket.exists() {
            (seen, absent) = (true, 0);
        } else {
            absent += 1;
        }
        if absent >= if seen { 2 } else { 4 } {
            break "the environment's wineserver is gone";
        }
    };
    b.shutdown(Instant::now());
    done.store(true, Ordering::Relaxed);
    let _ = beat.join();
    let mb = env_dir.join(vmmate_filewire::MAILBOX_REL);
    if let Ok(d) = crate::guestfs::open_dir(&env_dir, &mb) {
        let _ = crate::guestfs::unlink_in(&d, vmmate_filewire::ALIVE_FILE, &mb);
    }
    eprintln!("vmmate {BROKER_ARG}: stopped ({reason})");
    egress::write_broker_state(dir, "stopped");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_parse_strictly() {
        let ok: Vec<String> = [
            "--home",
            "/h",
            "--env",
            "e1",
            "--env-dir",
            "/h/envs/e1",
            "--server-socket",
            "/tmp/s/socket",
            "--panel",
            "/a/vmmate-filepanel",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let a = parse(&ok).unwrap();
        assert_eq!(a.env, "e1");
        assert_eq!(a.panel, Path::new("/a/vmmate-filepanel"));
        let mut bad = ok.clone();
        bad[3] = "../x".into();
        assert!(parse(&bad).is_none(), "an environment id is a name");
        assert!(parse(&ok[..9]).is_none());
        let mut extra = ok.clone();
        extra.extend(["--x".into(), "y".into()]);
        assert!(parse(&extra).is_none());
    }

    #[test]
    fn off_by_default_starts_nothing() {
        if crate::rustmods::switch_wanted(SWITCH) {
            return; // the runner's environment turned it on
        }
        let home = std::env::temp_dir().join(format!("fd-off-{}", std::process::id()));
        ensure_broker(&home, "e1", &home.join("env"), &home.join("server")).unwrap();
        assert!(!broker_dir(&home, "e1").exists());
    }
}
