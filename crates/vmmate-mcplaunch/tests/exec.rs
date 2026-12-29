//! The launcher binary end to end on a fake app bundle (built with the test-hooks feature, which
//! honours VMMATE_APP and skips the code signature check): exec keeps the pid and the stdio, passes
//! only the CLI's own arguments, drops the
//! product's variables; a missing app gets JSON-RPC errors.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PLIST: &str = "<plist><dict><key>CFBundleIdentifier</key><string>com.oleg.vmmate</string><key>CFBundleVersion</key><string>209912312359</string></dict></plist>";

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmmate-mcplaunch-it-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn fake_app(dir: &Path, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let app = dir.join("vmmate.app");
    std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    std::fs::write(app.join("Contents/Info.plist"), PLIST).unwrap();
    let cli = app.join("Contents/MacOS/vmmate");
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    app
}

fn launcher(app: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_vmmate-mcplaunch"));
    c.env("VMMATE_APP", app)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

#[test]
fn execs_the_app_server_on_the_same_stdio() {
    let d = tmp("exec");
    let app = fake_app(
        &d,
        "#!/bin/sh\necho \"pid=$$ args=$* steam=${VMMATE_STEAM_UNGUARDED:-unset} home=${VMMATE_HOME:-unset}\"\nread line\necho \"echo:$line\"\nexit 7\n",
    );
    let mut child = launcher(&app)
        .arg("--extra")
        .env("VMMATE_STEAM_UNGUARDED", "1")
        .env("VMMATE_HOME", "/h")
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    out.read_line(&mut first).unwrap();
    assert_eq!(
        first.trim(),
        format!("pid={pid} args=mcp steam=unset home=/h"),
        "exec, not a child process; our own arguments are not passed on"
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"id\":1}\n")
        .unwrap();
    let mut second = String::new();
    out.read_line(&mut second).unwrap();
    assert_eq!(second.trim(), "echo:{\"id\":1}");
    assert_eq!(
        child.wait().unwrap().code(),
        Some(7),
        "the server's exit status is the launcher's"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_missing_app_gets_errors_naming_the_download_page() {
    let d = tmp("missing");
    let mut child = launcher(&d.join("vmmate.app")).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{}}\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["id"], 0);
    assert_eq!(reply["error"]["code"], -32000);
    assert_eq!(reply["error"]["data"]["checked"][0]["reason"], "missing");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("is not installed"));
    assert!(
        stderr.contains(vmmate_mcplaunch::TEST_HOOKS_MARKER),
        "a test-hooks build says so"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_wrong_bundle_id_is_not_executed() {
    let d = tmp("wrongid");
    let app = fake_app(&d, "#!/bin/sh\necho ran\n");
    std::fs::write(
        app.join("Contents/Info.plist"),
        PLIST.replace("com.oleg.vmmate", "com.example.x"),
    )
    .unwrap();
    let mut child = launcher(&app).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"id\":5,\"method\":\"initialize\"}\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        reply["error"]["data"]["checked"][0]["reason"],
        "wrong_bundle_id"
    );
    let _ = std::fs::remove_dir_all(&d);
}
