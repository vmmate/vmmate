// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! The Wine oracle (docs/designs/crt-complete.md): vmmate-crt against Wine's own
//! ucrtbase.dll and msvcrt.dll, run by tests/engine/crtoracle.c under Linux Wine. Runs only with
//! `VMMATE_WINE_ORACLE=1` and `x86_64-w64-mingw32-gcc` + `wine` (`VMMATE_WINE`) on PATH; otherwise
//! each test prints `SKIP wine_oracle` and passes. `VMMATE_ORACLE_ITERS` (default 20000) sets the
//! random cases per family, `VMMATE_ORACLE_SEED` the seed. `VMMATE_ORACLE_ARCH=i686`
//! builds the oracle with i686-w64-mingw32-gcc and runs it under 32-bit Wine against
//! Wine's i386 DLLs and our i686 faces (`VMMATE_ORACLE_DLLS`, default Wine dir
//! /usr/lib/i386-linux-gnu/wine/i386-windows); printf arguments are then packed as an i386
//! `va_list` ([`va`]).
//!
//! A difference is a test failure unless it is a triaged known class (listed per test, each with
//! the Wine test or source line that decides it).

#![allow(clippy::unwrap_used, reason = "test harness")]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::OnceLock;

#[path = "../../src/fmt/vapack.rs"]
#[allow(dead_code, reason = "shared with the unit tests")]
mod vapack;

/// The oracle's architecture: `x86_64` (default) or `i686` (`VMMATE_ORACLE_ARCH`).
pub fn arch() -> &'static str {
    if std::env::var("VMMATE_ORACLE_ARCH").ok().as_deref() == Some("i686") {
        "i686"
    } else {
        "x86_64"
    }
}

/// The oracle's `va_list` bytes for printf format `f` and arguments as 8-byte slots.
#[allow(dead_code, reason = "used by wine_oracle.rs only")]
pub fn va(f: &[u8], slots: &[u64]) -> Vec<u8> {
    vapack::pack(f, slots, arch() == "i686")
}

fn cc(lang: &str) -> String {
    format!("{}-w64-mingw32-{lang}", arch())
}

fn work_dir() -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("oracle-{}", arch()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub struct Oracle {
    child: Child,
    tx: ChildStdin,
    rx: BufReader<ChildStdout>,
}

impl Oracle {
    pub fn ask(&mut self, line: &str) -> String {
        writeln!(self.tx, "{line}").unwrap();
        self.tx.flush().unwrap();
        let mut s = String::new();
        self.rx.read_line(&mut s).unwrap();
        assert!(!s.is_empty(), "oracle died on: {line}");
        s.trim_end().to_string()
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        let _ = writeln!(self.tx, "quit");
        let _ = self.tx.flush();
        let _ = self.child.wait();
    }
}

fn have(cmd: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {cmd} >/dev/null"))
        .status()
        .is_ok_and(|s| s.success())
}

fn exe() -> Option<&'static PathBuf> {
    static EXE: OnceLock<Option<PathBuf>> = OnceLock::new();
    EXE.get_or_init(|| {
        if std::env::var("VMMATE_WINE_ORACLE").ok().as_deref() != Some("1") {
            return None;
        }
        if !have(&cc("gcc")) || !have(&wine()) {
            return None;
        }
        let dir = work_dir();
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/engine/crtoracle.c");
        let out = dir.join("crtoracle.exe");
        let ok = Command::new(cc("gcc"))
            .args(["-O1", "-o"])
            .arg(&out)
            .arg(&src)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "crtoracle.c did not build");
        // vmmate's own DLLs beside the exe (crtoracle's U and M), with Wine's copies as *_wine.dll
        if let Ok(src) = std::env::var("VMMATE_ORACLE_DLLS") {
            let wine_dir = std::env::var("VMMATE_WINE_DLLDIR").unwrap_or_else(|_| {
                if arch() == "i686" {
                    "/usr/lib/i386-linux-gnu/wine/i386-windows".into()
                } else {
                    "/usr/lib/x86_64-linux-gnu/wine/x86_64-windows".into()
                }
            });
            for m in ["ucrtbase", "msvcrt"] {
                let ours = PathBuf::from(&src).join(format!("vmmate_{m}.dll"));
                if ours.is_file() {
                    std::fs::copy(&ours, dir.join(format!("vmmate_{m}.dll"))).unwrap();
                    std::fs::copy(
                        PathBuf::from(&wine_dir).join(format!("{m}.dll")),
                        dir.join(format!("{m}_wine.dll")),
                    )
                    .unwrap();
                }
            }
        }
        let prefix = dir.join("wineprefix");
        let _ = Command::new(wine())
            .args(["wineboot", "-i"])
            .env("WINEPREFIX", &prefix)
            .env("WINEDEBUG", "-all")
            .env("WINEDLLOVERRIDES", "mscoree,mshtml=")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("wineserver")
            .arg("-w")
            .env("WINEPREFIX", &prefix)
            .status();
        Some(out)
    })
    .as_ref()
}

fn wine() -> String {
    std::env::var("VMMATE_WINE").unwrap_or_else(|_| "wine".into())
}

/// The oracle, or None (and a SKIP line) without Wine.
pub fn oracle(test: &str) -> Option<Oracle> {
    let Some(exe) = exe() else {
        println!(
            "SKIP wine_oracle {test}: VMMATE_WINE_ORACLE=1 with wine and {}-w64-mingw32-gcc needed",
            arch()
        );
        return None;
    };
    let prefix = work_dir().join("wineprefix");
    let mut child = Command::new(wine())
        .arg(exe)
        .env("WINEPREFIX", prefix)
        .env("WINEDEBUG", "-all")
        .env("WINEDLLOVERRIDES", "mscoree,mshtml=")
        .env("VMMATE_CRT2", crt2())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let tx = child.stdin.take().unwrap();
    let rx = BufReader::new(child.stdout.take().unwrap());
    Some(Oracle { child, tx, rx })
}

/// A C++ helper under tests/engine (`NAME.cpp`) built with the arch's mingw g++ (static runtime)
/// beside crtoracle.exe, or None without the compiler or the oracle.
#[allow(dead_code, reason = "used by wine_oracle.rs only")]
pub fn cxx_exe(name: &str) -> Option<PathBuf> {
    let dir = exe()?.parent()?.to_path_buf();
    if !have(&cc("g++")) {
        return None;
    }
    let src =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("../../tests/engine/{name}.cpp"));
    let out = dir.join(format!("{name}.exe"));
    let ok = Command::new(cc("g++"))
        .args(["-O1", "-static", "-o"])
        .arg(&out)
        .arg(&src)
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "{name}.cpp did not build");
    Some(out)
}

/// Runs a helper exe under the oracle's Wine prefix with `VMMATE_CRT2=1`: its stdout.
#[allow(dead_code, reason = "used by wine_oracle.rs only")]
pub fn run_exe(exe: &PathBuf, args: &[&str]) -> String {
    let prefix = work_dir().join("wineprefix");
    let out = Command::new(wine())
        .arg(exe)
        .args(args)
        .current_dir(exe.parent().unwrap())
        .env("WINEPREFIX", prefix)
        .env("WINEDEBUG", "-all")
        .env("WINEDLLOVERRIDES", "mscoree,mshtml=")
        .env("VMMATE_CRT2", crt2())
        .stderr(Stdio::null())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).replace('\r', "")
}

pub fn iters() -> usize {
    std::env::var("VMMATE_ORACLE_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20000)
}

/// xorshift64*: the seed from `VMMATE_ORACLE_SEED` (default 1).
pub struct Rng(u64);
impl Rng {
    pub fn new(salt: u64) -> Self {
        let s: u64 = std::env::var("VMMATE_ORACLE_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        Rng((s ^ salt.wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    pub fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len() as u64) as usize]
    }
}

pub fn hex(b: &[u8]) -> String {
    if b.is_empty() {
        return "-".into();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn hex16(w: &[u16]) -> String {
    if w.is_empty() {
        return "-".into();
    }
    w.iter()
        .map(|x| format!("{:02x}{:02x}", x & 0xff, x >> 8))
        .collect()
}

#[allow(dead_code, reason = "used by some test families")]
pub fn unhex(s: &str) -> Vec<u8> {
    if s == "-" {
        return Vec::new();
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

/// A failure report that stops after 20 lines.
#[derive(Default)]
pub struct Diffs {
    pub n: usize,
    pub known: std::collections::BTreeMap<&'static str, usize>,
    pub lines: Vec<String>,
}
impl Diffs {
    pub fn add(&mut self, s: String) {
        self.n += 1;
        if self.lines.len() < 20 {
            self.lines.push(s);
        }
    }
    pub fn known(&mut self, class: &'static str) {
        *self.known.entry(class).or_default() += 1;
    }
    pub fn finish(&self, what: &str, cases: usize) {
        println!(
            "ORACLE {what}: {cases} cases, {} mismatch(es), known {:?}",
            self.n, self.known
        );
        assert!(
            self.n == 0,
            "{what}: {} mismatches:\n{}",
            self.n,
            self.lines.join("\n")
        );
    }
}

/// Whether crtoracle's U and M (vmmate's DLLs) are ours (`VMMATE_ORACLE_DLLS` named them).
#[allow(dead_code, reason = "used by some test families")]
pub fn have_faces() -> bool {
    std::env::var("VMMATE_ORACLE_DLLS").is_ok()
}

/// `VMMATE_CRT2` for the oracle's processes: `VMMATE_ORACLE_CRT2` (default 1; 0 runs the faces
/// switched off, every export forwarding to Wine's copy).
fn crt2() -> String {
    std::env::var("VMMATE_ORACLE_CRT2").unwrap_or_else(|_| "1".into())
}

/// The faces run switched on (VMMATE_ORACLE_CRT2 not 0).
#[allow(dead_code, reason = "used by wine_oracle_math.rs only")]
pub fn crt2_on() -> bool {
    crt2() != "0"
}
