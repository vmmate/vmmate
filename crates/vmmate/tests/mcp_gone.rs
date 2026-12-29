//! Regression tests for `vmmate mcp` exiting cleanly when the agent client disappears:
//! 1. With stdout and stderr readers already closed, SIGTERM must exit cleanly with code 128+15
//!    (not abort on EPIPE inside `eprintln!`).
//! 2. Closing stdin must exit cleanly with code 0.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

struct TmpHome(PathBuf);

impl TmpHome {
    fn new(tag: &str) -> Self {
        // Short path under /tmp so background selftest's Unix socket fits SUN_LEN (104).
        let p = PathBuf::from(format!("/tmp/vmm-gone-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TmpHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct KillOnDrop(Option<Child>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "runs the vmmate binary under test, not an engine"
)]
fn spawn_mcp(home: &TmpHome) -> Child {
    Command::new(env!("CARGO_BIN_EXE_vmmate"))
        .arg("mcp")
        .env("VMMATE_HOME", &home.0)
        .env("HOME", &home.0)
        .env_remove("VMMATE_MCP_TOOLS")
        .env_remove("DIRHELPER_USER_DIR_SUFFIX")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn vmmate mcp")
}

fn wait_exit(child: &mut Child, limit: Duration) -> ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "vmmate mcp did not exit within {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn ping_once(stdin: &mut impl Write, stdout: &mut BufReader<impl std::io::Read>) {
    writeln!(
        stdin,
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}}"
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    let n = stdout.read_line(&mut line).expect("read ping reply");
    assert!(n > 0, "eof before ping reply");
    let v: serde_json::Value = serde_json::from_str(&line).expect("ping reply JSON");
    assert_eq!(v["id"], 1, "unexpected ping reply: {v}");
    assert!(v.get("result").is_some(), "expected result: {v}");
}

#[test]
fn sigterm_with_closed_stdout_and_stderr_exits_with_code_143() {
    let home = TmpHome::new("sigterm");
    let mut guard = KillOnDrop(Some(spawn_mcp(&home)));
    let child = guard.0.as_mut().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let stderr = child.stderr.take().unwrap();

    ping_once(&mut stdin, &mut stdout);

    // Close both stdout and stderr readers so writes from the server fail with EPIPE.
    drop(stdout);
    drop(stderr);

    let pid = child.id() as libc::pid_t;
    // SAFETY: sending SIGTERM to the child process we just spawned.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);

    let status = wait_exit(child, Duration::from_secs(30));
    guard.0 = None;
    drop(stdin);

    assert_eq!(
        status.signal(),
        None,
        "expected clean _exit(143), not termination by signal: {status:?}"
    );
    assert_eq!(
        status.code(),
        Some(128 + libc::SIGTERM),
        "expected exit code 128+SIGTERM: {status:?}"
    );
}

#[test]
fn closing_stdin_exits_cleanly() {
    let home = TmpHome::new("eof");
    let mut guard = KillOnDrop(Some(spawn_mcp(&home)));
    let child = guard.0.as_mut().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    ping_once(&mut stdin, &mut stdout);
    drop(stdin);

    let status = wait_exit(child, Duration::from_secs(30));
    guard.0 = None;

    assert!(
        status.success(),
        "expected clean exit on stdin EOF: {status:?}"
    );
}
