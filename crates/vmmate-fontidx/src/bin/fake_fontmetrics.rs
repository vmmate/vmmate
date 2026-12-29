//! A stand-in for the font metrics helper (docs/specs/font-metrics-helper.md), for this crate's
//! tests: it speaks the protocol and answers from files in its own directory, written by the
//! test that copied it there.
//!
//! - `version.txt`: the `--version` line (default `vmmate-fontmetrics 1 7`);
//! - `resp-<i>.bin` (or `resp-default.bin`): the bytes answered to request `i` (default status 0);
//! - `sleep-<i>`: milliseconds to wait before answering request `i`;
//! - `exit-after`: `<n> <code>`, exit with `code` after `n` responses (`kill`: SIGKILL itself);
//! - `half-<i>`: write only the first half of response `i`, then exit 0;
//! - `version-exit`, `version-sleep`: `--version` exits with that code, or sleeps that many
//!   milliseconds first; `version-remove`: `--version` deletes its own file after answering;
//!   `version-hold`: `--version` starts a copy of itself (`--hold <ms>`) with stdin and stderr
//!   null and stdout inherited that sleeps that many milliseconds, before printing its line and
//!   exiting without waiting;
//! - it appends `version` or `batch` to `runs.log`, each request's path to `requests.log`, and
//!   its environment's size and open descriptors to `inherited.log`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

fn dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
        .unwrap_or_default()
}

fn log(name: &str, line: &[u8]) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir().join(name))
    {
        let _ = f.write_all(line);
        let _ = f.write_all(b"\n");
    }
}

fn main() {
    let d = dir();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--version"] => {
            log("runs.log", b"version");
            let num = |name: &str| {
                std::fs::read_to_string(d.join(name))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
            };
            if let Some(ms) = num("version-sleep") {
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            if let Some(ms) = num("version-hold")
                && let Ok(exe) = std::env::current_exe()
            {
                let _ = std::process::Command::new(exe)
                    .args(["--hold", &ms.to_string()])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::inherit())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
            let v = std::fs::read_to_string(d.join("version.txt"))
                .unwrap_or_else(|_| "vmmate-fontmetrics 1 7".into());
            println!("{}", v.trim_end());
            if d.join("version-remove").exists()
                && let Ok(exe) = std::env::current_exe()
            {
                let _ = std::fs::remove_file(exe);
            }
            if let Some(code) = num("version-exit") {
                std::process::exit(code as i32);
            }
        }
        ["--hold", ms] => {
            let Ok(ms) = ms.parse::<u64>() else {
                std::process::exit(2);
            };
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
        ["--batch", "1"] => {
            log("runs.log", b"batch");
            // what the helper inherited: its environment and open descriptors (IDX-7)
            let fds: Vec<String> = std::fs::read_dir("/dev/fd")
                .map(|rd| {
                    rd.filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
                        .collect()
                })
                .unwrap_or_default();
            log(
                "inherited.log",
                format!("env={} fds={}", std::env::vars_os().count(), fds.join(",")).as_bytes(),
            );
            let exit_after: Option<(usize, String)> = std::fs::read_to_string(d.join("exit-after"))
                .ok()
                .and_then(|s| {
                    let mut w = s.split_whitespace();
                    Some((w.next()?.parse().ok()?, w.next()?.to_string()))
                });
            let mut stdin = std::io::stdin().lock();
            let mut stdout = std::io::stdout().lock();
            for i in 0.. {
                if let Some((n, code)) = &exit_after
                    && i == *n
                {
                    let _ = stdout.flush();
                    if code == "kill" {
                        // SAFETY: signals this process only.
                        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
                    }
                    std::process::exit(code.parse().unwrap_or(1));
                }
                let mut len = [0u8; 4];
                if stdin.read_exact(&mut len).is_err() {
                    break;
                }
                let len = u32::from_le_bytes(len) as usize;
                if !(1..=4096).contains(&len) {
                    std::process::exit(3);
                }
                let mut path = vec![0u8; len];
                if stdin.read_exact(&mut path).is_err() || path.first() != Some(&b'/') {
                    std::process::exit(3);
                }
                log("requests.log", &path);
                if let Some(ms) = std::fs::read_to_string(d.join(format!("sleep-{i}")))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                {
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                }
                let mut resp = std::fs::read(d.join(format!("resp-{i}.bin")))
                    .or_else(|_| std::fs::read(d.join("resp-default.bin")))
                    .unwrap_or_else(|_| b"MFM1\0\0\0\0\0\0\0\0".to_vec());
                let half = d.join(format!("half-{i}")).exists();
                if half {
                    resp.truncate(resp.len() / 2);
                }
                if stdout
                    .write_all(&resp)
                    .and_then(|()| stdout.flush())
                    .is_err()
                {
                    std::process::exit(1);
                }
                if half {
                    std::process::exit(0);
                }
            }
        }
        ["--batch", _] => std::process::exit(2),
        _ => std::process::exit(2),
    }
}
