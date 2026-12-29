//! Downloads through Apple's `/usr/bin/curl`, as the controller's installer fetches do
//! (vmmate links no TLS stack of its own). curl only moves bytes: what it returns is trusted
//! only after the feed signature (feed) or the size and sha256 from the signed feed (archive)
//! match. `-q` first, so no `~/.curlrc` changes the transfer; `--globoff`; HTTPS only (and
//! redirects HTTPS only), except plain HTTP to a loopback address and `file:///` paths in local tests.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::feed::check_url;

#[derive(Debug, Clone)]
pub struct Request<'a> {
    pub url: &'a str,
    pub max_bytes: u64,
    pub timeout: Duration,
    pub allow_loopback_http: bool,
}

/// Fetch `req.url` into `dest` (created new; must not exist). `progress(bytes so far)` is
/// called about twice a second; `cancelled()` stops the transfer.
pub fn fetch(
    req: &Request,
    dest: &Path,
    progress: &dyn Fn(u64),
    cancelled: &dyn Fn() -> bool,
) -> Result<u64, String> {
    check_url(req.url, req.allow_loopback_http)?;
    if dest.symlink_metadata().is_ok() {
        return Err(format!("{} already exists", dest.display()));
    }
    // check_url admitted http:// and file:// only as local test transports
    let proto = if req.url.starts_with("http://") {
        "=http"
    } else if req.url.starts_with("file://") {
        "=file"
    } else {
        "=https"
    };
    let mut cmd = Command::new("/usr/bin/curl");
    cmd.arg("-q")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--globoff",
            "--location",
        ])
        .args([
            "--proto",
            proto,
            "--proto-redir",
            "=https",
            "--max-redirs",
            "5",
        ])
        .args(["--connect-timeout", "20"])
        .args(["--max-time", &req.timeout.as_secs().max(1).to_string()])
        .args(["--max-filesize", &req.max_bytes.to_string()])
        .args(["--user-agent", "vmmate-updater"])
        .arg("--output")
        .arg(dest)
        .args(["--url", req.url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    curl_env(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("curl: {e}"))?;
    let t0 = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {}
            Err(e) => return Err(format!("curl: {e}")),
        }
        let got = dest.metadata().map(|m| m.len()).unwrap_or(0);
        progress(got);
        if cancelled()
            || got > req.max_bytes
            || t0.elapsed() > req.timeout + Duration::from_secs(30)
        {
            // our own child
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(dest);
            return Err(if cancelled() {
                "cancelled".into()
            } else {
                "the download is larger than expected or took too long".into()
            });
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        use std::io::Read;
        let _ = e.read_to_string(&mut err);
    }
    if !status.success() {
        let _ = std::fs::remove_file(dest);
        let err = err.trim();
        let err: String = err.chars().take(300).collect();
        return Err(format!(
            "download failed ({}){}",
            status
                .code()
                .map_or("signal".to_string(), |c| format!("curl exit {c}")),
            if err.is_empty() {
                String::new()
            } else {
                format!(": {err}")
            }
        ));
    }
    let n = dest
        .symlink_metadata()
        .map_err(|e| format!("{}: {e}", dest.display()))?;
    if !n.file_type().is_file() {
        return Err("the download is not a file".into());
    }
    progress(n.len());
    Ok(n.len())
}

/// The proxy variables curl honours: the only part of the environment it gets.
const PROXY_VARS: &[&str] = &[
    "https_proxy",
    "HTTPS_PROXY",
    "http_proxy",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
];

/// curl's environment (security audit L1): cleared, then only the user's proxy settings, so
/// `CURL_CA_BUNDLE`, `SSL_CERT_FILE`, `CURL_HOME` and the like never reach it (integrity comes
/// from the feed's signature and the archive's sha256, but a swapped CA store should not even
/// be possible). `HOME` is not passed either (`-q` already skips `.curlrc`).
pub(crate) fn curl_env(cmd: &mut Command) {
    cmd.env_clear();
    for k in PROXY_VARS {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
}

#[cfg(test)]
mod env_tests {
    #[test]
    fn curl_gets_only_the_proxy_variables() {
        let mut cmd = std::process::Command::new("/usr/bin/env");
        cmd.env("CURL_CA_BUNDLE", "/tmp/evil.pem");
        super::curl_env(&mut cmd);
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let k = line.split('=').next().unwrap_or("");
            assert!(super::PROXY_VARS.contains(&k), "curl would inherit {k}");
        }
        assert!(
            !text.contains("CURL_CA_BUNDLE") && !text.contains("PATH="),
            "{text}"
        );
    }
}
