//! `vmmate nocrash -- <cmd>` (hostcrash.rs) as the harness wrappers run it (scripts/nocrash.sh):
//! a TERM, INT or HUP sent to the wrapper reaches the command, and the wrapper then ends with that
//! signal, so stopping a wrapped check.sh never orphans it.

#![allow(
    clippy::disallowed_methods,
    reason = "runs the controller binary under test unconfined, as the harness wrappers do"
)]

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn wait_file(p: &std::path::Path) -> String {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(s) = std::fs::read_to_string(p)
            && s.ends_with('\n')
        {
            return s;
        }
        assert!(Instant::now() < end, "{} never written", p.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn signals_to_the_wrapper_reach_the_command() {
    let d = std::env::temp_dir().join(format!("vmm-nocrash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let pidf = d.join(format!("pid-{sig}"));
        // the command reports its pid, then waits; it dies of the forwarded signal
        let mut c = Command::new(env!("CARGO_BIN_EXE_vmmate"));
        // default dispositions: a harness under nohup or `&` ignores HUP and INT, and an
        // ignored signal is inherited through the wrapper (as without it)
        // SAFETY: signal(2) is async-signal-safe; nothing else runs between fork and exec.
        unsafe {
            use std::os::unix::process::CommandExt;
            c.pre_exec(|| {
                for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                    libc::signal(s, libc::SIG_DFL);
                }
                Ok(())
            });
        }
        let mut w = c
            .args(["nocrash", "--", "/bin/sh", "-c"])
            .arg("echo $$ > \"$0\"; exec /bin/sleep 60")
            .arg(&pidf)
            .env("VMMATE_HOME", d.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let child: i32 = wait_file(&pidf).trim().parse().unwrap();
        // (the sh has exec'd sleep by the time it runs: wait for that)
        std::thread::sleep(Duration::from_millis(200));
        // SAFETY: kill(2) on the wrapper this test started.
        assert_eq!(unsafe { libc::kill(w.id() as i32, sig) }, 0);
        let end = Instant::now() + Duration::from_secs(20);
        let st = loop {
            if let Some(st) = w.try_wait().unwrap() {
                break st;
            }
            assert!(Instant::now() < end, "the wrapper outlived signal {sig}");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(st.signal(), Some(sig), "signal {sig}: {st:?}");
        // SAFETY: kill(pid, 0) only probes.
        let alive = unsafe { libc::kill(child, 0) } == 0;
        assert!(!alive, "the command outlived signal {sig}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_command_status_comes_back() {
    let st = Command::new(env!("CARGO_BIN_EXE_vmmate"))
        .args(["nocrash", "--", "/bin/sh", "-c", "exit 7"])
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(7));
}
