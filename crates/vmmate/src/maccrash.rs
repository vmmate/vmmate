//! macOS crash reports of a run's host processes (docs/compat/mac-crashes-20261030.md).
//!
//! When a host process of ours dies of a signal (wine, wineserver, the preloader, our helpers),
//! ReportCrash writes `~/Library/Logs/DiagnosticReports/<name>-<date>.ips` some seconds later
//! (and may show a "quit unexpectedly" dialog); older reports move to its `Retired/`
//! subfolder. That folder is readable without a privacy prompt. The Windows-side report
//! (crash.rs) says what the guest program did; this one says where the host process died
//! (exception, faulting thread, frames in ntdll.so / the emulator / libsystem).
//!
//! A run's reports: an `.ips` of one of our process names whose file time lies in the run's
//! window (its start, to its end plus `LAG_MS` for ReportCrash's delay). The reports carry no pid
//! the controller recorded, so a crash of another run in the same window can match; the result
//! says so (`matched`). They are copied (never moved) into the run's record as
//! `mac-crash-<incident>.ips`, and the results carry a one-line summary of each. Copies already
//! made are kept: `status` and `run_log` call this again and pick up late reports.
//! `scripts/mac-crashes.py` reads the same reports for harnesses and triage (symbolication,
//! signatures, resource/jetsam/panic reports, the unified log).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::crash::Window;

/// ReportCrash writes a report a few seconds after the process died (longer under load).
const LAG_MS: u64 = 120_000;
/// A report's file time may lag the run's start by the file system's granularity.
const SLACK_MS: u64 = 2_000;
/// Most reports a run's result carries.
const MAX_REPORTS: usize = 8;
/// Most bytes read of one report (wine's with every thread is ~0.2-2 MB).
const REPORT_CAP: u64 = 8 * 1024 * 1024;
/// Most directory entries looked at (the Retired folder keeps hundreds).
const MAX_NAMES: usize = 20_000;
/// Frames of the crashing thread in a summary.
const FRAMES: usize = 6;

/// Our host processes' names (an `.ips` is named `<process>-<date>[.n].ips`).
pub fn is_our_process(name: &str) -> bool {
    matches!(
        name,
        "wine" | "wine64" | "wineserver" | "wine-preloader" | "wine64-preloader"
    ) || ["vmmate", "envhost", "xtajit"]
        .iter()
        .any(|p| name.starts_with(p))
}

/// Whether a parsed report is really ours: another Wine install (CrossOver, Homebrew, Whisky)
/// names its processes `wine` too. Ours: a bundle id of vmmate, or an executable under
/// `~/.vmmate`, a vmmate.app bundle, or this repo's (or its main checkout's) `target/`.
pub fn report_is_ours(header: &Value, body: &Value) -> bool {
    let bundle = header
        .get("bundleID")
        .and_then(Value::as_str)
        .or_else(|| {
            body.get("bundleInfo")
                .and_then(|b| b.get("CFBundleIdentifier"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    if bundle.starts_with("com.oleg.vmmate") {
        return true;
    }
    let Some(path) = body.get("procPath").and_then(Value::as_str) else {
        return false;
    };
    let lower = path.to_ascii_lowercase();
    if lower.contains("/vmmate.app/") {
        return true;
    }
    if let Some(home) = std::env::var_os("HOME").and_then(|h| h.into_string().ok())
        && path.starts_with(&format!("{home}/.vmmate/"))
    {
        return true;
    }
    let manifest = env!("CARGO_MANIFEST_DIR");
    let root = Path::new(manifest)
        .ancestors()
        .nth(2)
        .and_then(Path::to_str)
        .unwrap_or(manifest);
    let main_root = root.split("/.claude/worktrees/").next().unwrap_or(root);
    path.contains("/target/") && (path.starts_with(root) || path.starts_with(main_root))
}

/// The process name of a report file name (`wine-2026-10-27-100035.ips` -> `wine`).
fn process_of(file: &str) -> Option<&str> {
    let stem = file.strip_suffix(".ips")?;
    // the date: the first "-20dd-dd-dd-" from the right
    let b = stem.as_bytes();
    let mut i = stem.len();
    while i > 0 {
        i -= 1;
        if b[i] == b'-'
            && stem.len() >= i + 18
            && stem[i + 1..i + 3] == *"20"
            && b[i + 5] == b'-'
            && b[i + 8] == b'-'
            && b[i + 11] == b'-'
        {
            return Some(&stem[..i]);
        }
    }
    None
}

/// ReportCrash's folders: `~/Library/Logs/DiagnosticReports` and its `Retired/`.
pub fn report_dirs() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let d = Path::new(&home).join("Library/Logs/DiagnosticReports");
    vec![d.join("Retired"), d]
}

fn mtime_ms(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Our reports in `dirs` whose file time lies in the window, oldest first, as (time, path).
fn candidates(dirs: &[PathBuf], w: Window) -> Vec<(u64, PathBuf)> {
    let now = crate::run::now_ms();
    let until = w
        .until_ms
        .unwrap_or(now)
        .saturating_add(LAG_MS)
        .min(now + SLACK_MS);
    let mut out = Vec::new();
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(d) else {
            continue;
        };
        for e in rd.take(MAX_NAMES).flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            if !process_of(name).is_some_and(is_our_process) {
                continue;
            }
            // no link followed: a regular file only
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if !m.file_type().is_file() {
                continue;
            }
            let t = mtime_ms(&m);
            if t + SLACK_MS >= w.since_ms && t <= until {
                out.push((t, e.path()));
            }
        }
    }
    out.sort();
    out
}

/// Our reports in `dirs` written since `since_ms`, oldest first (`vmmate diagnostics`).
pub(crate) fn ours_since(dirs: &[PathBuf], since_ms: u64) -> Vec<(u64, PathBuf)> {
    candidates(
        dirs,
        Window {
            since_ms,
            until_ms: None,
        },
    )
}

/// The two JSON documents of an `.ips`: the one-line header and the body.
pub fn parse_ips(text: &str) -> Option<(Value, Value)> {
    let (h, b) = text.split_once('\n')?;
    let header: Value = serde_json::from_str(h).ok()?;
    let body: Value = serde_json::from_str(b.trim()).ok()?;
    (header.is_object() && body.is_object()).then_some((header, body))
}

fn frame_text(f: &Value, images: &[Value]) -> String {
    let img = f
        .get("imageIndex")
        .and_then(Value::as_u64)
        .and_then(|i| images.get(i as usize));
    let iname = img
        .and_then(|i| i.get("name").and_then(Value::as_str))
        .unwrap_or("");
    let off = f.get("imageOffset").and_then(Value::as_u64).unwrap_or(0);
    match f.get("symbol").and_then(Value::as_str) {
        Some(s) => {
            let src = match (
                f.get("sourceFile").and_then(Value::as_str),
                f.get("sourceLine").and_then(Value::as_u64),
            ) {
                (Some(file), Some(line)) => format!(" ({file}:{line})"),
                _ => String::new(),
            };
            format!("{s}{src} [{iname}]")
        }
        None if iname.is_empty() => format!("<no image>+{off:#x}"),
        None => format!("{iname}+{off:#x}"),
    }
}

/// A report's summary: process, pid, time, exception, faulting thread, top frames, the
/// libsystem abort message (`asi`), and the incident id.
pub fn summarize(header: &Value, body: &Value) -> Value {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let exc = body.get("exception").cloned().unwrap_or(Value::Null);
    let threads = body
        .get("threads")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let ft = body
        .get("faultingThread")
        .and_then(Value::as_u64)
        .map(|i| i as usize)
        .or_else(|| {
            threads
                .iter()
                .position(|t| t.get("triggered").and_then(Value::as_bool) == Some(true))
        });
    let th = ft
        .and_then(|i| threads.get(i))
        .cloned()
        .unwrap_or(Value::Null);
    let images = body
        .get("usedImages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // an abort's origin, when the report has it; else the crashing thread's frames
    let frames: Vec<String> = body
        .get("lastExceptionBacktrace")
        .and_then(Value::as_array)
        .or_else(|| th.get("frames").and_then(Value::as_array))
        .map(|fs| {
            fs.iter()
                .take(FRAMES)
                .map(|f| frame_text(f, &images))
                .collect()
        })
        .unwrap_or_default();
    let asi = body.get("asi").and_then(Value::as_object).and_then(|m| {
        m.iter().find_map(|(lib, v)| {
            let msg = v.as_array()?.first()?.as_str()?;
            Some(format!("{lib}: {msg}"))
        })
    });
    json!({
        "process": s(body, "procName").or_else(|| s(header, "name")),
        "pid": body.get("pid"),
        "parent": s(body, "parentProc"),
        "time": s(body, "captureTime").or_else(|| s(header, "timestamp")),
        "exception": s(&exc, "type"),
        "signal": s(&exc, "signal"),
        "subtype": s(&exc, "subtype"),
        "thread": ft,
        "thread_name": s(&th, "name").or_else(|| s(&th, "queue")),
        "frames": frames,
        "asi": asi,
        "incident": s(body, "incident").or_else(|| s(header, "incident_id")),
    })
}

fn read_capped(p: &Path) -> Option<String> {
    use std::io::Read;
    let f = std::fs::File::open(p).ok()?;
    let mut buf = Vec::new();
    f.take(REPORT_CAP).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// A record file name for an incident id: `mac-crash-<id>.ips` (letters, digits and `-` only).
fn record_name(incident: &str) -> String {
    let id: String = incident
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(64)
        .collect();
    format!("mac-crash-{id}.ips")
}

/// Most reports parsed (not served from the cache) per call.
const MAX_PARSES: usize = 32;
const CACHE_NAME: &str = "mac-crash-cache.json";

/// `record` over the given report folders (tests pass their own). Every source file is decided
/// once per record folder: the cache (`mac-crash-cache.json`, source name -> summary or null for
/// "not ours / not a crash") keeps `status` and `run_log` from re-parsing megabytes per call.
pub fn record_in(dirs: &[PathBuf], w: Window, record_dir: &Path) -> Option<Value> {
    let cache_path = record_dir.join(CACHE_NAME);
    let mut cache: serde_json::Map<String, Value> = std::fs::read_to_string(&cache_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let mut dirty = false;
    let mut parsed = 0usize;
    let mut summaries = Vec::new();
    let mut paths = Vec::new();
    let now = crate::run::now_ms();
    for (t, p) in candidates(dirs, w).into_iter().rev() {
        if summaries.len() == MAX_REPORTS {
            break;
        }
        let key = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let sum = match cache.get(&key) {
            Some(Value::Null) => continue,
            Some(v) => v.clone(),
            None => {
                if parsed == MAX_PARSES {
                    break;
                }
                parsed += 1;
                let Some(text) = read_capped(&p) else {
                    continue;
                };
                let verdict = parse_ips(&text).and_then(|(h, b)| {
                    // crashes only (bug_type 309); hangs and resource reports are not a run's death
                    (h.get("bug_type").and_then(Value::as_str) == Some("309")
                        && report_is_ours(&h, &b))
                    .then(|| summarize(&h, &b))
                });
                let Some(sum) = verdict else {
                    // a report still being written may not parse yet: decide it later
                    if now.saturating_sub(t) > 60_000 {
                        cache.insert(key.clone(), Value::Null);
                        dirty = true;
                    }
                    continue;
                };
                let Some(inc) = sum.get("incident").and_then(Value::as_str) else {
                    continue;
                };
                let dst = record_dir.join(record_name(inc));
                if !dst.exists() {
                    let _ = crate::policy::write_durable(&dst, text.as_bytes());
                }
                cache.insert(key.clone(), sum.clone());
                dirty = true;
                sum
            }
        };
        let Some(inc) = sum.get("incident").and_then(Value::as_str) else {
            continue;
        };
        let dst = record_dir.join(record_name(inc));
        if !dst.exists() {
            // the copy is gone: decide again from the source next time
            cache.remove(&key);
            dirty = true;
            continue;
        }
        paths.push(dst);
        summaries.push(sum);
    }
    if dirty {
        let _ = crate::policy::write_durable(
            &cache_path,
            serde_json::to_string(&cache).unwrap_or_default().as_bytes(),
        );
    }
    if summaries.is_empty() {
        return None;
    }
    summaries.reverse();
    paths.reverse();
    Some(json!({
        "reports": paths,
        "summaries": summaries,
        "matched": "process name, bundle id or path, and time window (a concurrent run's crash can match); scripts/mac-crashes.py symbolicate <incident> resolves frames",
    }))
}

/// The macOS crash reports of our processes in a run's window, copied into its record.
pub fn record(w: Window, record_dir: &Path) -> Option<Value> {
    record_in(&report_dirs(), w, record_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../../scripts/testdata/mac-crash-wine.ips");

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "vmmate-maccrash-{tag}-{}-{}",
            std::process::id(),
            crate::run::now_ms()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn report_names_give_the_process() {
        assert_eq!(process_of("wine-2026-10-27-100035.ips"), Some("wine"));
        assert_eq!(
            process_of("mutation-e2f5c839f1ffcbc9-2026-10-30-094038.0005.ips"),
            Some("mutation-e2f5c839f1ffcbc9")
        );
        assert_eq!(
            process_of("vmmate-server-2026-10-27-100035.ips"),
            Some("vmmate-server")
        );
        assert_eq!(process_of("wine-2026.ips"), None);
        assert_eq!(process_of("wine.diag"), None);
        assert!(is_our_process("wineserver") && is_our_process("vmmate-server"));
        assert!(!is_our_process("recentsd"));
        assert!(!is_our_process("Safari"));
    }

    #[test]
    fn summarizes_the_crashing_thread() {
        let (h, b) = parse_ips(FIXTURE).unwrap();
        let s = summarize(&h, &b);
        assert_eq!(s["process"], "wine");
        assert_eq!(s["pid"], 81826);
        assert_eq!(s["exception"], "EXC_BREAKPOINT");
        assert_eq!(s["signal"], "SIGKILL");
        assert_eq!(s["thread"], 1);
        assert_eq!(s["thread_name"], "wine_sechost_service");
        assert_eq!(
            s["frames"][2],
            "get_mapping_info (virtual.c:3953) [ntdll.so]"
        );
        assert_eq!(s["frames"][3], "ntdll.so+0x62f4c");
        assert_eq!(s["incident"], "0488B64D-170B-4F58-BA76-C591999D8E0B");
        assert!(s["asi"].as_str().unwrap().contains("recursively lock"));
        assert!(parse_ips("{}").is_none());
        assert!(parse_ips("x\n{}").is_none());
    }

    #[test]
    fn a_runs_window_copies_its_reports_once() {
        let src = dir("src");
        let rec = dir("rec");
        std::fs::write(src.join("wine-2026-10-27-100035.ips"), FIXTURE).unwrap();
        std::fs::write(src.join("Safari-2026-10-27-100035.ips"), FIXTURE).unwrap();
        // another Wine install's crash (CrossOver): same process name, foreign bundle and path
        let foreign = FIXTURE
            .replace("com.oleg.vmmate.xarch", "com.codeweavers.CrossOver")
            .replace(
                "0488B64D-170B-4F58-BA76-C591999D8E0B",
                "AAAAAAAA-170B-4F58-BA76-C591999D8E0B",
            )
            .replace("/Users/USER/*/Wine.app", "/Applications/CrossOver.app");
        std::fs::write(src.join("wine-2026-10-27-100034.ips"), &foreign).unwrap();
        std::fs::write(src.join("wineserver-2026-10-27-100036.ips"), "garbage").unwrap();
        let hang = FIXTURE.replacen("\"bug_type\":\"309\"", "\"bug_type\":\"211\"", 1);
        std::fs::write(src.join("wine-2026-10-27-100037.ips"), hang).unwrap();
        let now = crate::run::now_ms();
        let w = Window {
            since_ms: now - 60_000,
            until_ms: Some(now),
        };
        let v = record_in(std::slice::from_ref(&src), w, &rec).expect("a report");
        assert_eq!(v["summaries"].as_array().unwrap().len(), 1, "{v}");
        let p = PathBuf::from(v["reports"][0].as_str().unwrap());
        assert_eq!(
            p.file_name().unwrap(),
            "mac-crash-0488B64D-170B-4F58-BA76-C591999D8E0B.ips"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), FIXTURE);
        let (fh, fb) = parse_ips(&foreign).unwrap();
        assert!(!report_is_ours(&fh, &fb));
        // the decisions are cached: a second call needs no source parse
        assert!(rec.join(CACHE_NAME).exists());
        // again: the copy is kept, the source untouched
        assert!(record_in(std::slice::from_ref(&src), w, &rec).is_some());
        assert!(src.join("wine-2026-10-27-100035.ips").exists());
        // a run that started after the report: none
        let later = Window {
            since_ms: now + 600_000,
            until_ms: None,
        };
        assert!(record_in(std::slice::from_ref(&src), later, &rec).is_none());
        // a missing folder: none
        assert!(record_in(&[src.join("nope")], w, &rec).is_none());
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&rec);
    }
}
