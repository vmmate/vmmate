//! Secret environment variables never reach a child process.
//!
//! The agents that drive the Mac run with credentials in their environment (API keys, database
//! URLs, access tokens). Inherited, they would reach every job, the controller, the Windows apps it
//! starts and their logs. [`DENYLIST`] names them (exact
//! names and `*` patterns, compared case-insensitively); `scripts/envscrub.py` and
//! `scripts/envscrub-lib.sh` read the same file for the job scripts, so the three cannot drift.
//!
//! The controller honours no override: [`scrub_process_env`] at its start and [`scrub_command`] /
//! [`retain_safe`] at its spawn sites remove every listed variable, so no Windows app ever sees one.

use std::ffi::{OsStr, OsString};
use std::process::Command;

/// The denylist (format in its header): `crates/vmmate-envscrub/denylist.txt`.
pub const DENYLIST: &str = include_str!("../denylist.txt");

/// The job scripts' override (exact names, comma or space separated); the controller ignores it.
pub const ALLOW_VAR: &str = "VMMATE_ENV_ALLOW";

/// The list's entries: (pattern, never-removed) pairs, comments and blank lines dropped.
fn entries() -> impl Iterator<Item = (&'static str, bool)> {
    DENYLIST.lines().filter_map(|l| {
        let e = l.split('#').next().unwrap_or("").trim();
        match e.strip_prefix('!') {
            Some(n) => Some((n.trim(), true)),
            None if e.is_empty() => None,
            None => Some((e, false)),
        }
    })
}

/// `*`-only glob, ASCII case-insensitive (the shell's nocasematch `case` and Python's fnmatch on
/// upper-cased names agree with it for the list's characters).
fn glob(p: &[u8], n: &[u8]) -> bool {
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, ni));
            pi += 1;
        } else if pi < p.len() && p[pi].eq_ignore_ascii_case(&n[ni]) {
            pi += 1;
            ni += 1;
        } else if let Some((sp, sn)) = star {
            pi = sp + 1;
            ni = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

/// Whether `name` is a secret the list names (and no `!` entry keeps). A name that is not UTF-8
/// is matched by its lossy form, so the ASCII parts the patterns test still count.
pub fn is_secret(name: &OsStr) -> bool {
    let n = name.to_string_lossy();
    let n = n.as_bytes();
    if entries().any(|(p, keep)| keep && p.as_bytes().eq_ignore_ascii_case(n)) {
        return false;
    }
    entries().any(|(p, keep)| !keep && glob(p.as_bytes(), n))
}

/// Removes every secret from an environment the caller builds (the confined processes' and the
/// controller's helpers' exact environments).
pub fn retain_safe(env: &mut Vec<(OsString, OsString)>) {
    env.retain(|(k, _)| !is_secret(k));
}

/// `env_remove` on `cmd` for every secret this process's environment holds and every one the
/// command sets itself, so the child inherits none whatever the command was built from.
pub fn scrub_command(cmd: &mut Command) -> &mut Command {
    let names: Vec<OsString> = std::env::vars_os()
        .map(|(k, _)| k)
        .chain(cmd.get_envs().map(|(k, _)| k.to_os_string()))
        .filter(|k| is_secret(k))
        .collect();
    for n in names {
        cmd.env_remove(n);
    }
    cmd
}

/// Removes every secret from this process's own environment; returns their names (never values).
///
/// # Safety
/// No other thread may exist or read the environment (`std::env::remove_var`): call it first thing
/// in `main`.
pub unsafe fn scrub_process_env() -> Vec<OsString> {
    let names: Vec<OsString> = std::env::vars_os()
        .map(|(k, _)| k)
        .filter(|k| is_secret(k))
        .collect();
    for n in &names {
        // SAFETY: the caller guarantees no other thread exists (this function's contract).
        unsafe { std::env::remove_var(n) };
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_parses_and_names_the_known_secrets() {
        assert!(entries().filter(|(_, k)| !k).count() >= 12);
        for p in entries().map(|(p, _)| p) {
            assert!(
                !p.is_empty()
                    && p.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'*'),
                "entry {p:?}: only letters, digits, _ and *"
            );
        }
        for n in [
            "CAPY_API_KEY",
            "GBRAIN_DATABASE_URL",
            "GBRAIN_DIRECT_DATABASE_URL",
            "SUPABASE_ACCESS_TOKEN",
            "VOYAGE_API_KEY",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "FAKE_API_KEY",
            "OPENAI_API_KEY",
            "NPM_TOKEN",
            "STRIPE_SECRET",
            "DATABASE_URL",
            "MY_DATABASE_URL_RO",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_ACCESS_KEY_ID",
            "AWS_SESSION_TOKEN",
            // the names that survived the first list
            "R2_SECRET_ACCESS_KEY",
            "DB_PASSWORD",
            "SENTRY_DSN",
            "GITHUB_TOKEN_RO",
            "SSH_AUTH_SOCK",
            "OPENAI_API_KEY_2",
            "R2_ACCESS_KEY_ID",
            "DEPLOY_PRIVATE_KEY",
            "VMMATE_PROXY_PASSWORD",
            "fake_api_key",
            "Gh_Token",
        ] {
            assert!(is_secret(OsStr::new(n)), "{n} must be removed");
        }
        for n in [
            "PATH",
            "HOME",
            "LANG",
            "WINEPREFIX",
            "WINEDEBUG",
            "VMMATE_GDI",
            "VMMATE_LOCK_GPU_TESTS",
            "LK_TOKEN",
            "VMMATE_TOKEN_FAST",
            "VMMATE_INSTALL_FAST",
            "LK_DEADLINE",
            "TOKENIZERS_PARALLELISM",
            "API_KEY_FILE",
            "SECRET",
            "VMMATE_API_SECRET_ID",
            "XAWS_REGION",
            "AWS_PROFILE",
            "AWS_REGION",
            "AWS_CONFIG_FILE",
            "R2_PROFILE",
            "SSH_AGENT_PID",
            ALLOW_VAR,
        ] {
            assert!(!is_secret(OsStr::new(n)), "{n} must stay");
        }
    }

    /// Every switch the engine's ntdll reads (vmmate-nt config.rs) and every product variable the
    /// controller passes to engine processes (policy.rs passes_through) survives the scrub: a pattern
    /// that matched VMMATE_TOKEN_FAST (*_TOKEN_*) turned TOK1 off in every process without a word.
    #[test]
    fn engine_switches_are_never_scrubbed() {
        let mut n = 0;
        for (src, open) in [
            (include_str!("../../vmmate-nt/src/config.rs"), "get(\""),
            (include_str!("../../vmmate/src/policy.rs"), "k == \""),
        ] {
            for part in src.split(open).skip(1) {
                let name = &part[..part.find('"').unwrap_or(0)];
                if name.starts_with("VMMATE_") {
                    assert!(
                        !is_secret(OsStr::new(name)),
                        "{name} is an engine switch, not a secret"
                    );
                    n += 1;
                }
            }
        }
        assert!(n >= 60, "found {n} switch names: the scan lost its sources");
    }

    #[test]
    fn glob_is_star_only_and_case_insensitive() {
        assert!(glob(b"*", b""));
        assert!(glob(b"A*B*C", b"axxbyyc"));
        assert!(!glob(b"A*B*C", b"axxbyy"));
        assert!(glob(b"*_TOKEN", b"X_TOKEN_TOKEN"));
        assert!(!glob(b"*_TOKEN", b"X_TOKENS"));
        assert!(glob(b"**X", b"x"));
    }

    #[test]
    fn retain_safe_drops_only_secrets() {
        let mut env: Vec<(OsString, OsString)> = [
            ("PATH", "/usr/bin"),
            ("FAKE_API_KEY", "planted"),
            ("WINEPREFIX", "/p"),
            ("CAPY_API_KEY", "planted"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        retain_safe(&mut env);
        let names: Vec<_> = env.iter().map(|(k, _)| k.to_str().unwrap()).collect();
        assert_eq!(names, ["PATH", "WINEPREFIX"]);
    }

    /// A child spawned through scrub_command sees neither an inherited nor an explicitly set secret.
    #[test]
    fn a_scrubbed_child_cannot_see_a_planted_fake_api_key() {
        let mut c = Command::new("/bin/sh");
        c.arg("-c")
            .arg("echo \"fake=${FAKE_API_KEY-unset} gh=${GH_TOKEN-unset} keep=${KEEP_ME-unset}\"")
            .env("FAKE_API_KEY", "planted")
            .env("GH_TOKEN", "planted")
            .env("KEEP_ME", "1");
        let out = scrub_command(&mut c).output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "fake=unset gh=unset keep=1"
        );
    }

    /// The process-wide scrub, checked in a child test process of its own (it edits this process's
    /// environment, which the other tests' threads read): the re-run with the marker set plants the
    /// secret, scrubs, and prints what a child of it sees.
    #[test]
    fn scrub_process_env_removes_a_planted_fake_api_key_for_every_later_child() {
        const MARK: &str = "VMMATE_ENVSCRUB_TEST_CHILD";
        if std::env::var_os(MARK).is_some() {
            // SAFETY: this re-run executes only this test (--exact, --test-threads=1), so this is
            // the only thread touching the environment.
            let removed = unsafe { scrub_process_env() };
            assert!(removed.iter().any(|n| n == "FAKE_API_KEY"));
            assert!(std::env::var_os("FAKE_API_KEY").is_none());
            let out = Command::new("/bin/sh")
                .arg("-c")
                .arg("echo \"fake=${FAKE_API_KEY-unset}\"")
                .output()
                .unwrap();
            println!("CHILD:{}", String::from_utf8_lossy(&out.stdout).trim());
            return;
        }
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::scrub_process_env_removes_a_planted_fake_api_key_for_every_later_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(MARK, "1")
            .env("FAKE_API_KEY", "planted")
            .output()
            .unwrap();
        let s = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{s}");
        assert!(s.contains("CHILD:fake=unset"), "{s}");
    }
}
