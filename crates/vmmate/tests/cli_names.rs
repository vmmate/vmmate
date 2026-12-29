//! CLI smoke tests: the controller answers as `vmmate` and resolves `VMMATE_HOME` / `~/.vmmate`.
//! Never touches the real home: every run gets a temp HOME.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("vmmate-cli-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(std::fs::canonicalize(&p).unwrap())
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "runs the controller binary under test, not an engine"
)]
fn run(exe: &Path, home: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut c = Command::new(exe);
    c.args(args).env("HOME", home).env_remove("VMMATE_HOME");
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn stdout(o: &Output) -> String {
    assert!(o.status.success(), "{o:?}");
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn answers_as_vmmate() {
    let t = Tmp::new("names");
    let ver = format!("vmmate {}", env!("CARGO_PKG_VERSION"));
    let exe = Path::new(env!("CARGO_BIN_EXE_vmmate"));
    assert_eq!(stdout(&run(exe, &t.0, &[], &["--version"])), ver);
    let o = run(exe, &t.0, &[], &[]);
    let usage = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2));
    assert!(usage.starts_with("vmmate: "), "{usage}");
    assert!(
        usage.contains("claude mcp add --scope user vmmate -- vmmate mcp"),
        "{usage}"
    );
}

#[test]
fn home_env_override() {
    let t = Tmp::new("env");
    let exe = Path::new(env!("CARGO_BIN_EXE_vmmate"));
    let home = |env: &[(&str, &str)]| stdout(&run(exe, &t.0, env, &["home"]));
    assert_eq!(home(&[("VMMATE_HOME", "/vm/new")]), "/vm/new");
    // No override: ~/.vmmate.
    assert_eq!(home(&[]), t.0.join(".vmmate").display().to_string());
    std::fs::create_dir(t.0.join(".vmmate")).unwrap();
    assert_eq!(home(&[]), t.0.join(".vmmate").display().to_string());
}
