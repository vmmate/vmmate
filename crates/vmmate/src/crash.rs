//! Crash reports for agents (docs/designs/crash-reports.md; engine glue patch
//! engine/patches/0195-winedbg-crash-reports-and-vmmate-wording.patch).
//!
//! The engine's winedbg (started by the crashing process through AeDebug) writes what the crash
//! dialog's "Show Details" shows (exception, faulting address, registers, stack, backtrace,
//! modules, threads, system) to `C:\ProgramData\vmmate\crashes\<time>-<pid>-<program>.txt`, with
//! or without a dialog. The modal dialog shows only with `VMMATE_CRASH_DIALOG=1` in the crashing
//! process's environment (`crash_dialog: true`, the status-bar app's launches for the person);
//! unset (COM servers, service processes) or `0` (every other MCP `run` and `launch`) ends the
//! process at once.
//!
//! The controller copies the reports that belong to a run (`Window`: new since its start, within
//! its lifetime, a joined run's own program's) into the run's record (`record/crash-<name>`) and surfaces the first one as `crash`
//! (its record path and the first `HEAD_LINES` lines) in the run, launch, status and run_log
//! results. The reports are guest-written data: read through `guestfs` (no link followed, a
//! regular file, capped), named in the record by a sanitized name, never interpreted.
//!
//! With `VMMATE_CRASH_SIG=1` in the controller's environment (default off;
//! docs/designs/crash-reports.md "Signatures") the description also carries `signature` (the
//! first report's signature: vmmate-crashsig's id, key and fields), `signatures` (each report's
//! id) and `known` (the best row of vmmate-compatdb's known-issue table, or null). Computed on
//! this Mac from the copies already read; nothing is sent anywhere. A signature is advisory (the
//! guest writes the report) and no action follows from it.

use std::ffi::CString;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// The reports' directory below an environment's directory.
pub const GUEST_DIR: &str = "drive_c/ProgramData/vmmate/crashes";
/// The variable the engine's winedbg reads in the crashing process's environment.
pub const DIALOG_ENV: &str = "VMMATE_CRASH_DIALOG";
/// Lines of a report the results carry.
pub const HEAD_LINES: usize = 40;
/// Most bytes read of one report (a full backtrace with modules is ~10-60 KB); a longer one is cut.
const REPORT_CAP: u64 = 512 * 1024;
/// Most reports read per run (a crash loop writes one per process).
const MAX_REPORTS: usize = 8;
/// Most names read from the directory (the guest can fill it).
const MAX_NAMES: usize = 4096;
/// A report's file time may lag the run's start by the file system's granularity.
const SLACK_MS: u64 = 2_000;

/// The controller's switch for signatures in the results (on unless `0` since the all-on build).
pub const SIG_ENV: &str = "VMMATE_CRASH_SIG";

/// Whether signatures are on (read once).
pub fn sig_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| sig_switch(std::env::var(SIG_ENV).ok().as_deref()))
}

/// `VMMATE_CRASH_SIG`'s value: on unless exactly `0` (on by default since the all-on build,
/// docs/release/all-on-switches.md).
fn sig_switch(v: Option<&str>) -> bool {
    v != Some("0")
}

/// A report's signature as the results carry it and the known-issue row it matches
/// (vmmate-compatdb known.rs); each null when the report is none of the shapes vmmate-crashsig
/// reads, or matches no row.
pub fn signature(text: &str) -> (Value, Value) {
    let Some(s) = vmmate_crashsig::parse(text) else {
        return (Value::Null, Value::Null);
    };
    let known = match vmmate_compatdb::known::Table::bundled().best(&s) {
        Some(i) => json!({
            "id": i.id,
            "note": i.note,
            "internal": i.internal,
            "evidence": i.evidence,
            "profile": i.profile.as_ref().map(|p| json!({"key": p.key, "value": p.value})),
        }),
        None => Value::Null,
    };
    let sig = json!({
        "id": s.id(),
        "key": s.key(),
        "kind": s.kind.text(),
        "exception": s.exception,
        "detail": s.detail,
        "module": s.module,
        "rva": s.rva.map(|r| format!("{r:#x}")),
        "frames": s.frame_tokens(),
        "program": s.program,
        "code": s.code,
    });
    (sig, known)
}

/// `VMMATE_CRASH_DIALOG` for a run: "1" shows winedbg's dialog (a person's launch), "0" (as unset)
/// ends the crashed process at once with its report written (agents, harnesses).
pub fn dialog_value(dialog: bool) -> &'static str {
    if dialog { "1" } else { "0" }
}

/// A report's name as the record stores it: `crash-` and the guest's name with anything but
/// ASCII letters, digits, `.`, `-` and `_` replaced, at most 100 characters, ending in `.txt`.
pub fn record_name(guest_name: &str) -> String {
    let mut s: String = guest_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(100)
        .collect();
    while s.starts_with('.') {
        s.remove(0);
    }
    if !s.to_ascii_lowercase().ends_with(".txt") {
        s.push_str(".txt");
    }
    format!("crash-{s}")
}

/// The first `n` lines of a report (CRLF or LF).
pub fn head(text: &str, n: usize) -> String {
    text.lines()
        .take(n)
        .map(|l| l.trim_end_matches('\r'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The program a report names (its "Process: <pid> <path>" line).
pub(crate) fn program(text: &str) -> Option<String> {
    text.lines().take(4).find_map(|l| {
        let rest = l.trim_end_matches('\r').strip_prefix("Process: ")?;
        let path = rest.split_once(' ').map_or(rest, |(_, p)| p);
        Some(path.rsplit('\\').next().unwrap_or(path).to_string())
    })
}

/// The joined run a report names (its `Run: <id>` line, from the crashing process's VMMATE_RUN):
/// None for a report without the line (an engine before it), Some(None) for `Run: -` (a process
/// outside any joined run: the launch's or the environment's).
fn run_tag(text: &str) -> Option<Option<String>> {
    text.lines().take(4).find_map(|l| {
        let v = l.trim_end_matches('\r').strip_prefix("Run: ")?.trim();
        Some((!v.is_empty() && v != "-").then(|| v.to_string()))
    })
}

/// Whether a run owns a report. By its `Run:` line: a joined run owns its own id's, any other
/// run every report not naming another run (a joined run's crash is never the live launch's,
/// even while that run still lives). A report without the line (an older engine): a joined run
/// owns its program's (by name), any other run all.
fn owns(text: &str, own_id: Option<&str>, joined_program: Option<&str>) -> bool {
    match (run_tag(text), joined_program) {
        (Some(tag), Some(_)) => tag.is_some() && tag.as_deref() == own_id,
        (Some(tag), None) => tag.is_none() || tag.as_deref() == own_id,
        (None, Some(p)) => program(text).is_some_and(|q| q.eq_ignore_ascii_case(p.trim())),
        (None, None) => true,
    }
}

fn mtime_ms(st: &libc::stat) -> u64 {
    (st.st_mtime.max(0) as u64) * 1000 + (st.st_mtime_nsec.max(0) as u64) / 1_000_000
}

/// The record file listing the report names that existed when the run started (never this run's).
const BASELINE: &str = "crash-baseline";
/// The record file of a joined run naming its program: it owns only reports of that program.
const PROGRAM: &str = "crash-program";
/// The record file of a live launch listing reports a joined run took (not the launch's).
const CLAIMED: &str = "crash-claimed";
/// The record file naming the run's id (a report's `Run:` line names the joined run it is from).
const RUN: &str = "crash-run";
/// The variable naming a joined run's id in its process's environment: its children inherit it,
/// and the engine's winedbg (started by the crashing process, with its environment) writes it as
/// the report's `Run:` line, so a joined run owns exactly the crashes of its own process tree.
pub const RUN_ENV: &str = "VMMATE_RUN";

/// Which reports belong to a run: written after `since_ms` and before `until_ms` (its end; None:
/// still live), not present at its start (`baseline`), not taken by a joined run (`claim`), and
/// for a joined run only its own program's. A file time in the future (the guest can set any) is
/// never a run's.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub since_ms: u64,
    pub until_ms: Option<u64>,
}

/// The reports' names in `env_dir` now (regular files only; at most MAX_NAMES), with file times.
fn names(env_dir: &Path) -> Vec<(u64, String)> {
    scan(env_dir, |_, _| {})
}

/// `names`, with the open reports directory and its entries handed to `each` while it is open
/// (`prune` unlinks through the same descriptor).
fn scan(env_dir: &Path, each: impl FnOnce(&OwnedFd, &[(u64, CString)])) -> Vec<(u64, String)> {
    let dir = env_dir.join(GUEST_DIR);
    let Ok(fd) = crate::guestfs::open_dir(env_dir, &dir) else {
        return Vec::new();
    };
    let Ok(names) = crate::guestfs::list_at_max(&fd, &dir, MAX_NAMES) else {
        return Vec::new();
    };
    let mut files: Vec<(u64, CString)> = Vec::new();
    for n in names {
        // SAFETY: zeroed stat is a valid out buffer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is open, `n` NUL-terminated, `st` a local out-buffer; no link followed.
        if unsafe {
            libc::fstatat(
                fd.as_raw_fd(),
                n.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
            || st.st_mode & libc::S_IFMT != libc::S_IFREG
        {
            continue;
        }
        files.push((mtime_ms(&st), n));
    }
    each(&fd, &files);
    files
        .into_iter()
        .filter_map(|(t, n)| Some((t, n.into_string().ok()?)))
        .collect()
}

/// Most reports kept in the guest's directory: past this, a run's start deletes the oldest (a
/// crash loop writes one per process; nothing else ever removes them).
const KEEP: usize = 200;

/// Delete the oldest reports (by file time) past `KEEP`: regular files only (`scan`), unlinked by
/// name in the opened directory (unlinkat removes the entry itself, no link is followed).
/// Returns how many were deleted.
fn prune(fd: &OwnedFd, files: &[(u64, CString)]) -> usize {
    if files.len() <= KEEP {
        return 0;
    }
    let mut by_age: Vec<&(u64, CString)> = files.iter().collect();
    by_age.sort();
    let mut n = 0;
    for (_, name) in &by_age[..files.len() - KEEP] {
        // SAFETY: `fd` is open, `name` NUL-terminated.
        if unsafe { libc::unlinkat(fd.as_raw_fd(), name.as_ptr(), 0) } == 0 {
            n += 1;
        }
    }
    n
}

fn name_set(path: &Path) -> std::collections::HashSet<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// At a run's start: delete the oldest reports past `KEEP`, remember the reports already there
/// (they are never this run's), the run's id (`crash-run`: a report naming another run is not
/// this one's), and for a joined run (`program`: its exe), that it owns only its own reports.
/// A joined run never deletes: the live launch's reports may not be recorded yet.
pub fn baseline(env_dir: &Path, record_dir: &Path, run_id: &str, program: Option<&str>) {
    let mut deleted = 0;
    let joined = program.is_some();
    let mut list: Vec<String> = scan(env_dir, |fd, files| {
        if !joined {
            deleted = prune(fd, files)
        }
    })
    .into_iter()
    .map(|(_, n)| n)
    .collect();
    if deleted > 0 {
        list = names(env_dir).into_iter().map(|(_, n)| n).collect();
    }
    list.sort();
    let _ = crate::policy::write_durable(&record_dir.join(BASELINE), list.join("\n").as_bytes());
    let _ = crate::policy::write_durable(&record_dir.join(RUN), run_id.as_bytes());
    if let Some(p) = program {
        let base = p.rsplit(['\\', '/']).next().unwrap_or(p);
        let _ = crate::policy::write_durable(&record_dir.join(PROGRAM), base.as_bytes());
    }
}

/// A joined run took these reports: the live launch (`live_record_dir`) no longer shows them.
pub fn claim(live_record_dir: &Path, guest_names: &[String]) {
    if guest_names.is_empty() {
        return;
    }
    let mut set = name_set(&live_record_dir.join(CLAIMED));
    set.extend(guest_names.iter().cloned());
    let mut list: Vec<_> = set.into_iter().collect();
    list.sort();
    let _ =
        crate::policy::write_durable(&live_record_dir.join(CLAIMED), list.join("\n").as_bytes());
}

/// At most `cap` bytes of a report (a longer one is cut, with a note), through guestfs.
fn read_prefix(env_dir: &Path, path: &Path, cap: u64) -> Option<String> {
    use std::io::Read;
    let f = crate::guestfs::open_file(env_dir, path).ok()?;
    let mut buf = Vec::new();
    f.take(cap + 1).read_to_end(&mut buf).ok()?;
    let cut = buf.len() as u64 > cap;
    buf.truncate(cap as usize);
    let mut s = String::from_utf8_lossy(&buf).into_owned();
    if cut {
        s.push_str(&format!("\n[vmmate: report cut at {cap} bytes]\n"));
    }
    Some(s)
}

/// The reports in `env_dir` that belong to the run whose record is `record_dir` (see `Window`;
/// oldest first), as (guest name, content). Missing directory: none. Links, non-files and
/// unreadable entries are skipped.
pub fn collect(env_dir: &Path, w: Window, record_dir: &Path) -> Vec<(String, String)> {
    let now = crate::run::now_ms();
    let until = w.until_ms.unwrap_or(now).min(now) + SLACK_MS;
    let base = name_set(&record_dir.join(BASELINE));
    let claimed = name_set(&record_dir.join(CLAIMED));
    let only = std::fs::read_to_string(record_dir.join(PROGRAM)).ok();
    let own = std::fs::read_to_string(record_dir.join(RUN)).ok();
    let dir = env_dir.join(GUEST_DIR);
    let mut found: Vec<(u64, String)> = names(env_dir)
        .into_iter()
        .filter(|(t, n)| {
            *t + SLACK_MS >= w.since_ms && *t <= until && !base.contains(n) && !claimed.contains(n)
        })
        .collect();
    found.sort();
    let mut out = Vec::new();
    // newest last; keep the last MAX_REPORTS that pass the program filter
    for (_, name) in found.into_iter().rev() {
        if out.len() == MAX_REPORTS {
            break;
        }
        let Some(text) = read_prefix(env_dir, &dir.join(&name), REPORT_CAP) else {
            continue;
        };
        if !owns(&text, own.as_deref().map(str::trim), only.as_deref()) {
            continue;
        }
        out.push((name, text));
    }
    out.reverse();
    out
}

/// The crash notice's copy of report `guest_name` in the record (crashwatch.rs, made once
/// winedbg has stopped writing it): written when there is none, and again when it is longer than
/// the copy a `status` made while winedbg was still writing.
pub(crate) fn copy_report(record_dir: &Path, guest_name: &str, text: &str) -> PathBuf {
    let p = record_dir.join(record_name(guest_name));
    if std::fs::metadata(&p).map_or(true, |m| m.len() < text.len() as u64) {
        let _ = crate::policy::write_durable(&p, text.as_bytes());
    }
    p
}

/// Copy the reports of a run (see `collect`) into its record directory and describe the first:
/// `{"path", "program", "reports", "head", "names"}` (None: the run left no report). Copies
/// already made are kept (status and run_log call this again). With [`sig_on`] it adds
/// `signature`, `signatures` and `known` (see the module docs).
pub fn record(env_dir: &Path, w: Window, record_dir: &Path) -> Option<Value> {
    record_with(env_dir, w, record_dir, sig_on())
}

fn record_with(env_dir: &Path, w: Window, record_dir: &Path, sig: bool) -> Option<Value> {
    let reports = collect(env_dir, w, record_dir);
    let mut paths: Vec<PathBuf> = Vec::new();
    for (name, text) in &reports {
        let p = record_dir.join(record_name(name));
        if !p.exists() {
            let _ = crate::policy::write_durable(&p, text.as_bytes());
        }
        paths.push(p);
    }
    let (_, first) = reports.first()?;
    let mut v = json!({
        "path": paths[0],
        "program": program(first),
        "reports": paths,
        "head": head(first, HEAD_LINES),
    });
    if sig {
        let all: Vec<(Value, Value)> = reports.iter().map(|(_, t)| signature(t)).collect();
        v["signatures"] = all
            .iter()
            .zip(&paths)
            .map(|((s, _), p)| json!({"path": p, "id": s["id"]}))
            .collect();
        let (s, k) = all.into_iter().next().unwrap_or_default();
        v["signature"] = s;
        v["known"] = k;
    }
    Some(v)
}

/// The guest names of the reports `record` would describe (for `claim`).
pub fn names_of(env_dir: &Path, w: Window, record_dir: &Path) -> Vec<String> {
    collect(env_dir, w, record_dir)
        .into_iter()
        .map(|(n, _)| n)
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn signatures_are_on_unless_exactly_0() {
        assert!(super::sig_switch(None), "on since the all-on build");
        assert!(super::sig_switch(Some("1")));
        assert!(!super::sig_switch(Some("0")), "the kill switch");
    }

    use super::*;

    fn env(tag: &str) -> PathBuf {
        let r = std::env::temp_dir().join(format!("vmm-crash-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(r.join(GUEST_DIR)).unwrap();
        std::fs::create_dir_all(r.join("record")).unwrap();
        std::fs::canonicalize(&r).unwrap()
    }

    const ALL: Window = Window {
        since_ms: 0,
        until_ms: None,
    };

    fn set_mtime(p: &Path, ms: u64) {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms);
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    const REPORT: &str = "vmmate crash report\r\nProcess: 0120 C:\\apps\\fx\\fixture.exe\r\nUnhandled exception: page fault on write access to 0x00000000 in 64-bit code (0x0000000140001234).\r\nRegister dump:\r\n rip:0000000140001234\r\nBacktrace:\r\n=>0 0x0000000140001234 in fixture (+0x1234)\r\n";

    #[test]
    fn records_a_report_with_its_head_and_program() {
        let e = env("one");
        std::fs::write(
            e.join(GUEST_DIR)
                .join("20261029-104500-0120-fixture.exe.txt"),
            REPORT,
        )
        .unwrap();
        let v = record(&e, ALL, &e.join("record")).expect("a crash");
        assert_eq!(v["program"], "fixture.exe");
        let head = v["head"].as_str().unwrap();
        assert!(head.contains("Unhandled exception: page fault"));
        assert!(head.contains("Backtrace:") && !head.contains('\r'));
        let p = PathBuf::from(v["path"].as_str().unwrap());
        assert_eq!(p.parent().unwrap(), e.join("record"));
        assert_eq!(
            p.file_name().unwrap(),
            "crash-20261029-104500-0120-fixture.exe.txt"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), REPORT);
        // a second call keeps the copy and reports the same
        assert_eq!(
            record(&e, ALL, &e.join("record")).unwrap()["path"],
            v["path"]
        );
        let _ = std::fs::remove_dir_all(&e);
    }

    #[test]
    fn older_reports_links_and_missing_dirs_are_not_this_runs() {
        let e = env("old");
        let d = e.join(GUEST_DIR);
        std::fs::write(d.join("old.txt"), REPORT).unwrap();
        let future = crate::run::now_ms() + 3_600_000;
        assert!(
            record(
                &e,
                Window {
                    since_ms: future,
                    until_ms: None
                },
                &e.join("record")
            )
            .is_none()
        );
        // a link the guest planted is never followed
        let outside = e.join("secret.txt");
        std::fs::write(&outside, "secret").unwrap();
        std::fs::remove_file(d.join("old.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("link.txt")).unwrap();
        assert!(record(&e, ALL, &e.join("record")).is_none());
        // the reports directory itself a link: nothing read
        std::fs::remove_dir_all(&d).unwrap();
        std::fs::create_dir_all(e.join("elsewhere")).unwrap();
        std::fs::write(e.join("elsewhere/x.txt"), REPORT).unwrap();
        std::os::unix::fs::symlink(e.join("elsewhere"), &d).unwrap();
        assert!(record(&e, ALL, &e.join("record")).is_none());
        let _ = std::fs::remove_dir_all(&e);
        assert!(record(&e, ALL, &e.join("record")).is_none());
    }

    #[test]
    fn only_reports_new_since_the_runs_start_and_not_from_the_future() {
        let e = env("win");
        let d = e.join(GUEST_DIR);
        let rec = e.join("record");
        let now = crate::run::now_ms();
        // the previous run's report, written just before this run started (within the slack)
        std::fs::write(d.join("prev.txt"), REPORT).unwrap();
        baseline(&e, &rec, "r1", None);
        let w = Window {
            since_ms: now,
            until_ms: None,
        };
        assert!(
            record(&e, w, &rec).is_none(),
            "a report present at start is not this run's"
        );
        // a report the guest dated an hour ahead is never a run's
        std::fs::write(d.join("future.txt"), REPORT).unwrap();
        set_mtime(&d.join("future.txt"), now + 3_600_000);
        assert!(record(&e, w, &rec).is_none());
        // after the run ended: a later report is the next run's
        std::fs::write(d.join("later.txt"), REPORT).unwrap();
        let ended = Window {
            since_ms: now.saturating_sub(60_000),
            until_ms: Some(now.saturating_sub(30_000)),
        };
        set_mtime(&d.join("later.txt"), now.saturating_sub(1_000));
        assert!(record(&e, ended, &rec).is_none());
        std::fs::remove_file(d.join("later.txt")).unwrap();
        // a new one during the run is
        std::fs::write(d.join("new.txt"), REPORT).unwrap();
        let v = record(&e, w, &rec).expect("this run's report");
        assert!(
            v["path"].as_str().unwrap().ends_with("crash-new.txt"),
            "{v}"
        );
        let _ = std::fs::remove_dir_all(&e);
    }

    #[test]
    fn without_a_run_line_a_joined_run_owns_its_programs_reports_and_the_launch_loses_them() {
        let e = env("join");
        let d = e.join(GUEST_DIR);
        let launch = e.join("record");
        let joined = e.join("record-j");
        std::fs::create_dir_all(&joined).unwrap();
        baseline(&e, &launch, "launch", None);
        baseline(&e, &joined, "joined", Some("C:\\apps\\fx\\FIXTURE.EXE"));
        let app = REPORT.replace("C:\\apps\\fx\\fixture.exe", "C:\\apps\\app\\app.exe");
        std::fs::write(d.join("a-app.txt"), &app).unwrap();
        std::fs::write(d.join("b-fixture.txt"), REPORT).unwrap();
        let j = record(&e, ALL, &joined).expect("the joined run's report");
        assert_eq!(j["reports"].as_array().unwrap().len(), 1);
        assert_eq!(j["program"], "fixture.exe");
        claim(&launch, &names_of(&e, ALL, &joined));
        let l = record(&e, ALL, &launch).expect("the launch's report");
        assert_eq!(l["reports"].as_array().unwrap().len(), 1);
        assert_eq!(l["program"], "app.exe");
        let _ = std::fs::remove_dir_all(&e);
    }

    #[test]
    fn a_report_over_the_cap_is_read_as_a_prefix() {
        let e = env("big");
        let mut big = REPORT.to_string();
        while (big.len() as u64) <= REPORT_CAP {
            big.push_str("  0x0000000140001234 in fixture (+0x1234)\r\n");
        }
        std::fs::write(e.join(GUEST_DIR).join("big.txt"), &big).unwrap();
        let v = record(&e, ALL, &e.join("record")).expect("a capped report");
        assert!(v["head"].as_str().unwrap().contains("Unhandled exception"));
        let saved = std::fs::read_to_string(v["path"].as_str().unwrap()).unwrap();
        assert!(saved.len() as u64 <= REPORT_CAP + 64);
        assert!(saved.ends_with("[vmmate: report cut at 524288 bytes]\n"));
        let _ = std::fs::remove_dir_all(&e);
    }

    /// A report as the engine writes it now: with the crashing process's `Run:` line.
    fn tagged(exe: &str, run: &str) -> String {
        REPORT.replace("C:\\apps\\fx\\fixture.exe", exe).replacen(
            "\r\nUnhandled",
            &format!("\r\nRun: {run}\r\nUnhandled"),
            1,
        )
    }

    #[test]
    fn a_joined_run_owns_its_process_trees_reports_by_run_line_even_while_live() {
        let e = env("tag");
        let d = e.join(GUEST_DIR);
        let launch = e.join("record");
        let joined = e.join("record-j");
        std::fs::create_dir_all(&joined).unwrap();
        baseline(&e, &launch, "launch", None);
        baseline(&e, &joined, "joined", Some("C:\\apps\\fx\\fixture.exe"));
        // the joined run's child of another name, and a process of the launch with the joined
        // run's program name
        std::fs::write(d.join("a-child.txt"), tagged("C:\\x\\child.exe", "joined")).unwrap();
        std::fs::write(
            d.join("b-fixture.txt"),
            tagged("C:\\apps\\fx\\fixture.exe", "-"),
        )
        .unwrap();
        assert_eq!(run_tag(&tagged("C:\\a.exe", "-")), Some(None));
        // the launch's status while the joined run lives (nothing claimed yet): not the run's
        let l = record(&e, ALL, &launch).expect("the launch's report");
        assert_eq!(l["reports"].as_array().unwrap().len(), 1);
        assert_eq!(l["program"], "fixture.exe");
        assert!(!launch.join(record_name("a-child.txt")).exists());
        let j = record(&e, ALL, &joined).expect("the joined run's report");
        assert_eq!(j["reports"].as_array().unwrap().len(), 1);
        assert_eq!(j["program"], "child.exe");
        // another joined run's report is neither's
        std::fs::write(d.join("c-other.txt"), tagged("C:\\x\\o.exe", "other")).unwrap();
        assert_eq!(
            record(&e, ALL, &launch).unwrap()["reports"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            record(&e, ALL, &joined).unwrap()["reports"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(&e);
    }

    #[test]
    fn a_runs_start_prunes_the_oldest_reports_past_keep() {
        let e = env("prune");
        let d = e.join(GUEST_DIR);
        for i in 0..KEEP + 5 {
            let p = d.join(format!("r{i:04}.txt"));
            std::fs::write(&p, REPORT).unwrap();
            set_mtime(&p, 1_000_000 + i as u64 * 1000);
        }
        std::os::unix::fs::symlink("/etc/hosts", d.join("zz-link.txt")).unwrap();
        baseline(&e, &e.join("record"), "r1", None);
        let left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|x| x.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            left.len(),
            KEEP + 1,
            "KEEP reports and the link (never touched)"
        );
        for i in 0..5 {
            assert!(
                !d.join(format!("r{i:04}.txt")).exists(),
                "oldest {i} deleted"
            );
        }
        assert!(d.join(format!("r{:04}.txt", KEEP + 4)).exists());
        let base = std::fs::read_to_string(e.join("record").join(BASELINE)).unwrap();
        assert_eq!(base.lines().count(), KEEP);
        let _ = std::fs::remove_dir_all(&e);
    }

    #[test]
    fn a_joined_runs_start_never_prunes() {
        let e = env("prune-joined");
        let d = e.join(GUEST_DIR);
        for i in 0..KEEP + 5 {
            let p = d.join(format!("r{i:04}.txt"));
            std::fs::write(&p, REPORT).unwrap();
            set_mtime(&p, 1_000_000 + i as u64 * 1000);
        }
        baseline(
            &e,
            &e.join("record"),
            "j1",
            Some("C:\\apps\\fx\\fixture.exe"),
        );
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), KEEP + 5);
        let base = std::fs::read_to_string(e.join("record").join(BASELINE)).unwrap();
        assert_eq!(base.lines().count(), KEEP + 5);
        let _ = std::fs::remove_dir_all(&e);
    }

    #[test]
    fn signatures_only_with_the_switch() {
        let e = env("sig");
        std::fs::write(e.join(GUEST_DIR).join("a.txt"), REPORT).unwrap();
        std::fs::write(e.join(GUEST_DIR).join("b.txt"), "not a report").unwrap();
        let off = record_with(&e, ALL, &e.join("record"), false).unwrap();
        let mut keys: Vec<&String> = off.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            ["head", "path", "program", "reports"],
            "off: today's fields only"
        );
        let on = record_with(&e, ALL, &e.join("record"), true).unwrap();
        for k in ["path", "program", "reports", "head"] {
            assert_eq!(on[k], off[k], "{k} unchanged");
        }
        let s = &on["signature"];
        assert_eq!(s["kind"], "windows");
        assert_eq!(s["exception"], "access_violation");
        assert_eq!(s["detail"], "write:null");
        assert_eq!(s["module"], "fixture");
        assert_eq!(s["rva"], "0x1234");
        assert_eq!(s["program"], "fixture.exe");
        assert_eq!(
            s["key"],
            "windows|access_violation:write:null|fixture+0x1234"
        );
        assert!(s["id"].as_str().unwrap().starts_with("cs1-"));
        assert_eq!(on["known"], Value::Null, "the fixture is no known issue");
        let all = on["signatures"].as_array().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["id"], s["id"]);
        assert_eq!(
            all[1]["id"],
            Value::Null,
            "a text that is no report has no id"
        );
        let _ = std::fs::remove_dir_all(&e);
    }

    #[test]
    fn a_known_signature_names_its_row() {
        let issues = &vmmate_compatdb::known::Table::bundled().issues;
        let ki1 = issues.iter().find(|i| i.id == "KI-0001").unwrap();
        let rva = ki1.pattern.rva.unwrap()[0];
        let pc = 0x6800_0000u64 + rva;
        let uplay = format!(
            "vmmate crash report\r\nProcess: 0420 C:\\Ubisoft\\UplayWebCore.exe\r\nRun: -\r\nUnhandled exception: illegal instruction in wow64 32-bit code ({pc:#010x}).\r\nBacktrace:\r\n=>0 {pc:#010x} in libcef (+{rva:#x}) (0x0019f200)\r\n"
        );
        let (s, k) = signature(&uplay);
        assert_eq!(s["module"], "libcef");
        assert_eq!(k["id"], "KI-0001");
        assert_eq!(k["internal"], true);
        assert_eq!(k["profile"], Value::Null);
    }

    #[test]
    fn record_names_are_sanitized() {
        assert_eq!(record_name("../../x"), "crash-_.._x.txt");
        assert_eq!(record_name("a b\u{e9}.txt"), "crash-a_b_.txt");
        assert_eq!(record_name(".hidden"), "crash-hidden.txt");
        assert!(record_name(&"y".repeat(500)).len() <= 6 + 100 + 4);
        assert_eq!(dialog_value(false), "0");
        assert_eq!(dialog_value(true), "1");
    }
}
