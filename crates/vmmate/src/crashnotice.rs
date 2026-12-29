//! The crash notice (docs/designs/crash-notice.md; `VMMATE_CRASH_NOTICE`, on unless `=0`).
//!
//! With the switch on, a person's launch (`crash_dialog: true`) runs with winedbg's dialogs off,
//! and the controller alone decides whether the person hears of a fault: a fault in a program that
//! has closed its windows and is on its way out is recorded and nothing shows; every other fault
//! gets one calm notice per launch from the menu-bar app (never a modal dialog).
//!
//! This file holds what needs no runtime: the rule ([`decide`]), the evidence it is fed
//! ([`facts`]), the tap on the engine log ([`Tap`]), the launch's record of its faults
//! (`record/crash-notice.json`) and the watcher's wake-up. The registry value that turns
//! winedbg's boxes off on an engine without the fixed glue is crashbridge.rs. The controller's side (the window
//! list, the report wait, the launch's end) is runtime.rs's child `crashwatch.rs`.
//!
//! How a fault is learned of (both existing sources):
//! - the engine log: kernelbase prints `wine: Unhandled ... (thread NNNN), starting debugger...`
//!   from the faulting process before it starts winedbg. The log pump sees it as it is written;
//! - the crash report (crash.rs), written at once when winedbg attaches. A program that ends
//!   before the debugger is up (an exit already under way) leaves none: winedbg's attach fails.
//!
//! The fault line and the reports are guest-written text: they can cause a notice or a record
//! entry and nothing else.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

/// Whether the crash notice is on (on by default since the all-on build, `=0` kills; read once,
/// as crash.rs's `sig_on`).
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| vmmate_switches::CRASH_NOTICE.on())
}

fn lk<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---- the rule ---------------------------------------------------------------------------------

/// What the controller knows about one fault. `None` is "could not be found out" and never
/// counts in favour of silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// (1) The launch reached ready with a visible window before the fault.
    pub ready_before_fault: bool,
    /// (2) Visible top-level windows in the launch's environment when the fault was reported.
    pub visible_windows: Option<usize>,
    /// (3) The faulting process is the launch's own program.
    pub own_program: Option<bool>,
    /// Whether the launch has gone down since the fault: it ended, or it lost its last visible
    /// window. `None`: it still lives and the watcher's wait for it is not over.
    pub launch_down: Option<bool>,
    /// This launch has shown its one notice already.
    pub already_noticed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// A fault at exit: recorded, nothing shown.
    Silent,
    /// The launch's one notice.
    Notice,
    /// Would be a notice, but this launch has had its one: recorded only.
    Logged,
    /// Not a fault at exit, but the launch lived through the watcher's wait (another process's
    /// fault, a child the program recovered from): recorded only, since the notice says the
    /// program closed.
    Recorded,
    /// Not a fault at exit, and the launch still lives: decided when it goes down or the
    /// watcher's wait is over. Never written to the record.
    Pending,
}

impl Verdict {
    pub fn text(self) -> &'static str {
        match self {
            Verdict::Silent => "silent",
            Verdict::Notice => "notice",
            Verdict::Logged => "logged",
            Verdict::Recorded => "recorded",
            Verdict::Pending => "pending",
        }
    }
}

/// The rule. A fault is silent when the launch was ready with a window, nothing of it shows any
/// more and the fault is its own program's: a fault at exit. Every other fault is the launch's
/// one notice once the launch has gone down (the notice says the program closed, so that must
/// be true): while the launch lives the fault is pending, and when the launch lives through
/// the watcher's wait the fault is recorded only. The second field says why the fault is not
/// one at exit (the first condition that does not hold).
pub fn decide(f: &Facts) -> (Verdict, &'static str) {
    let why = if !f.ready_before_fault {
        "not_ready"
    } else if f.visible_windows.is_none() {
        "windows_unknown"
    } else if f.visible_windows != Some(0) {
        "window_up"
    } else if f.own_program.is_none() {
        "process_unknown"
    } else if f.own_program != Some(true) {
        "other_process"
    } else {
        return (Verdict::Silent, "at_exit");
    };
    let verdict = match f.launch_down {
        None => Verdict::Pending,
        Some(false) => Verdict::Recorded,
        Some(true) if f.already_noticed => Verdict::Logged,
        Some(true) => Verdict::Notice,
    };
    (verdict, why)
}

/// Whether a launch that lived when its fault was looked at has gone down since: it ended, or
/// it lost its last visible window (it had one at the fault and shows none now; a list that
/// could not be read says nothing).
pub fn went_down(ended: bool, windows_at_fault: Option<usize>, windows_now: Option<usize>) -> bool {
    ended || (windows_at_fault.is_some_and(|n| n > 0) && windows_now == Some(0))
}

/// How the launch's own program was found to have ended while a fault waited for its report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// By itself, with this exit code (the Windows code, or its low byte: non-zero for a crash).
    Code(i64),
    /// A launcher that handed off, and the app's processes are gone (no exit code exists).
    HandedOff,
    /// The controller stopped it (the person's Quit, an agent's stop).
    Stopped,
    /// A signal, or an end nobody recorded.
    Unknown,
}

/// What the watcher found out about one fault (crashwatch.rs), before the rule.
#[derive(Debug, Clone, Copy)]
pub struct Evidence<'a> {
    /// When the launch showed its first window (None: it has not).
    pub ready_at_ms: Option<u64>,
    pub fault_at_ms: u64,
    /// The launch's program (its C:\ path).
    pub exe: &'a str,
    /// Visible top-level windows, read right after the fault line (None: could not be read).
    pub windows: Option<usize>,
    /// The launch's program still ran after that read.
    pub running_after_read: bool,
    /// The fault's crash report, when winedbg wrote one.
    pub report: Option<&'a str>,
    /// How the launch ended during the wait for the report (None: it still ran at the end).
    pub ended: Option<End>,
    pub already_noticed: bool,
}

/// The rule's facts from the evidence. The window list was read after the fault, so it counts
/// only when the program could not have taken its windows down in between:
/// - with a report of a debugger that attached, the process was held from the attach to the
///   report's end: the list is the fault's only when the launch still ran after the read;
/// - without one (no report, or a report that says the attach failed), the program ended
///   before the debugger was up, which only an exit already under way does (a faulting thread
///   otherwise waits for the debugger): the list shows what is left.
///
/// The process is the launch's own program when the report names it. When no report names a
/// program: with a report that says the attach failed (the fixed glue's), when the launch
/// ended by itself with exit code 0, as a handed-off app, or on the controller's stop; with no
/// report at all, only on exit code 0 or the controller's stop. A handed-off launch has no exit
/// code, so without that report any death of its app looks alike: unknown, never silent.
pub fn facts(e: &Evidence) -> Facts {
    let held = e.report.filter(|t| !attach_failed(t));
    let named = e.report.filter(|t| names_program(t));
    let failed_attach = e.report.is_some_and(attach_failed);
    Facts {
        ready_before_fault: e.ready_at_ms.is_some_and(|r| r <= e.fault_at_ms),
        visible_windows: match (held, e.windows) {
            (Some(_), Some(_)) if !e.running_after_read => None,
            (_, n) => n,
        },
        own_program: match (held.or(named), e.ended) {
            (Some(text), _) => Some(same_program(text, e.exe)),
            (None, Some(End::Code(0) | End::Stopped)) => Some(true),
            (None, Some(End::HandedOff)) if failed_attach => Some(true),
            (None, _) => None,
        },
        launch_down: e.ended.map(|_| true),
        already_noticed: e.already_noticed,
    }
}

/// Whether a report says winedbg could not attach (engine patch 0195 writes the report's
/// header and `Attach: failed` then): the crashed process ended before the debugger was up.
pub fn attach_failed(report: &str) -> bool {
    report
        .lines()
        .take(6)
        .any(|l| l.trim_end_matches('\r') == "Attach: failed")
}

/// Whether a report's `Process:` line names a program (after a failed attach it may say
/// `unknown`).
pub fn names_program(report: &str) -> bool {
    report_process(report).is_some_and(|p| !p.is_empty() && !p.eq_ignore_ascii_case("unknown"))
}

/// Window classes of the environment's own shell (desktop, taskbar), which are no program's
/// windows: the helper's `SHELL_CLASSES` (crates/vmmate-helper/src/pump.rs).
const SHELL_CLASSES: [&str; 4] = ["Shell_TrayWnd", "Progman", "WorkerW", "#32769"];

pub(crate) fn visible_app_window(w: &Value) -> bool {
    w.get("visible").and_then(Value::as_bool) != Some(false)
        && w.get("class")
            .and_then(Value::as_str)
            .is_none_or(|c| !SHELL_CLASSES.contains(&c))
}

/// The visible windows of the helper's `windows` list (Runtime::windows): the list `launch`,
/// `close` and the menu-bar app's Quit use. That list holds top-level windows only, and its
/// `parent` is a window's owner (GetParent): an owned window (a dialog, a VB6 form under its
/// hidden owner) is on screen like any other and counts. A window without `visible` counts as
/// visible (an older helper), and the environment's own shell (its desktop and taskbar) is not a
/// program's window.
pub fn visible_top_level(windows: &Value) -> usize {
    windows
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| visible_app_window(w))
        .count()
}

/// The path a report names (its `Process: <pid> <path>` line).
pub fn report_process(report: &str) -> Option<&str> {
    report.lines().take(4).find_map(|l| {
        let rest = l.trim_end_matches('\r').strip_prefix("Process: ")?;
        Some(rest.split_once(' ').map_or("", |(_, p)| p).trim())
    })
}

/// Whether a report's process is the launch's program `exe` (its C:\ path): the same path
/// without regard to case or the kind of separator. A report that names no path is nobody's.
pub fn same_program(report: &str, exe: &str) -> bool {
    let norm = |s: &str| s.trim().replace('/', "\\").to_ascii_lowercase();
    report_process(report).is_some_and(|p| !p.is_empty() && norm(p) == norm(exe))
}

/// The program's file name for the notice (`C:\apps\x\App.exe` gives `App.exe`), reduced to
/// what a notification can show: at most 80 characters, no control characters.
pub fn program_name(exe: &str) -> String {
    exe.rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe)
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect()
}

// ---- the tap on the engine log ------------------------------------------------------------------

/// What kernelbase's `start_debugger` prints after the exception's text (dlls/kernelbase/debug.c).
pub const NEEDLE: &[u8] = b"starting debugger...";
/// Faults a tap holds for the watcher; more are counted, not kept (a crash loop).
const MAX_PENDING: usize = 8;
/// Bytes of a fault line kept.
const LINE_KEEP: usize = 300;

/// One fault line of the engine log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    /// When the pump saw the line (Unix ms).
    pub at_ms: u64,
    pub line: String,
}

#[derive(Default)]
struct TapState {
    pending: VecDeque<Fault>,
    dropped: u64,
    /// The engine log that fed it is gone: every line it will ever get is in.
    closed: bool,
}

/// A launch's fault lines, filled by its engine-log pump ([`crate::logcap::CappedLog::set_tap`]) and
/// emptied by the watcher.
#[derive(Default)]
pub struct Tap {
    state: Mutex<TapState>,
}

impl Tap {
    /// The log that fed this tap is gone (its `CappedLog` dropped: the pump thread has ended
    /// and the launch let go of it).
    pub fn close(&self) {
        lk(&self.state).closed = true;
        wake();
    }

    /// Whether every line the tap will get is in.
    pub fn is_closed(&self) -> bool {
        lk(&self.state).closed
    }

    /// One log line from the pump: kept when it is a fault line. True when it was (the watcher
    /// is woken).
    pub fn offer(&self, line: &[u8]) -> bool {
        self.offer_at(line, crate::run::now_ms())
    }

    fn offer_at(&self, line: &[u8], at_ms: u64) -> bool {
        if line.len() < NEEDLE.len() || !line.windows(NEEDLE.len()).any(|w| w == NEEDLE) {
            return false;
        }
        {
            let mut s = lk(&self.state);
            if s.pending.len() >= MAX_PENDING {
                s.dropped += 1;
                return true;
            }
            let keep = &line[..line.len().min(LINE_KEEP)];
            s.pending.push_back(Fault {
                at_ms,
                line: String::from_utf8_lossy(keep).trim_end().to_string(),
            });
        }
        wake();
        true
    }

    pub fn has_pending(&self) -> bool {
        !lk(&self.state).pending.is_empty()
    }

    /// The oldest fault not handled yet.
    pub fn take(&self) -> Option<Fault> {
        lk(&self.state).pending.pop_front()
    }

    /// Fault lines that came while the tap was full, since the last call.
    pub fn take_dropped(&self) -> u64 {
        std::mem::take(&mut lk(&self.state).dropped)
    }
}

// ---- the watcher's wake-up ------------------------------------------------------------------------

static WAKE: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());

/// Wake the watcher (a fault line came, a launch became live, the controller stops).
pub fn wake() {
    *lk(&WAKE.0) += 1;
    WAKE.1.notify_all();
}

/// Block until a wake since `seen` or `limit`; `seen` is brought up to date.
pub fn wait(seen: &mut u64, limit: Duration) {
    let g = lk(&WAKE.0);
    let (g, _) = WAKE
        .1
        .wait_timeout_while(g, limit, |n| *n == *seen)
        .unwrap_or_else(|e| e.into_inner());
    *seen = *g;
}

// ---- the launch's record ------------------------------------------------------------------------

/// The record file of a launch's faults and its one notice.
pub const RECORD: &str = "crash-notice.json";
/// Faults listed per launch (a crash loop); more only bump `more`.
const MAX_LISTED: usize = 32;

/// One handled fault, as the record lists it.
#[derive(Debug, Clone)]
pub struct Entry {
    pub fault: Fault,
    pub facts: Facts,
    pub verdict: Verdict,
    pub why: &'static str,
    /// The report copy in the record, when winedbg wrote one.
    pub report: Option<PathBuf>,
    /// Where the details are: the report copy, else the engine log.
    pub details: PathBuf,
}

/// The launch's record (an object with `faults`, `notice` and `more`); empty when there is none
/// or it does not parse.
pub fn load(record_dir: &Path) -> Value {
    std::fs::read(record_dir.join(RECORD))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({"faults": [], "notice": null, "more": 0}))
}

/// The launch's one notice (`run`, `program`, `details`, `at_ms`, `why`), once decided.
pub fn notice_of(record_dir: &Path) -> Option<Value> {
    let v = load(record_dir);
    v.get("notice").filter(|n| n.is_object()).cloned()
}

/// Add a handled fault to the launch's record; a `Notice` becomes the launch's notice unless it
/// has one (then the entry is written as `logged`). Returns the verdict as recorded.
pub fn append(record_dir: &Path, run_id: &str, program: &str, e: &Entry) -> Verdict {
    let mut v = load(record_dir);
    let has_notice = v.get("notice").is_some_and(Value::is_object);
    let verdict = match e.verdict {
        Verdict::Notice if has_notice => Verdict::Logged,
        other => other,
    };
    let entry = json!({
        "at_ms": e.fault.at_ms,
        "line": e.fault.line,
        "verdict": verdict.text(),
        "why": e.why,
        "ready_before_fault": e.facts.ready_before_fault,
        "visible_windows": e.facts.visible_windows,
        "own_program": e.facts.own_program,
        "launch_down": e.facts.launch_down,
        "report": e.report,
        "details": e.details,
    });
    let listed = v["faults"].as_array().map_or(0, Vec::len);
    if listed < MAX_LISTED {
        match v["faults"].as_array_mut() {
            Some(a) => a.push(entry),
            None => v["faults"] = json!([entry]),
        }
    } else {
        v["more"] = json!(v["more"].as_u64().unwrap_or(0) + 1);
    }
    if verdict == Verdict::Notice {
        v["notice"] = json!({
            "run": run_id,
            "program": program,
            "details": e.details,
            "at_ms": e.fault.at_ms,
            "why": e.why,
        });
    }
    let _ = crate::policy::write_durable(&record_dir.join(RECORD), v.to_string().as_bytes());
    verdict
}

/// `n` fault lines that were not decided (past the launch's limit, or dropped by a full tap):
/// counted, nothing else.
pub fn count_more(record_dir: &Path, n: u64) {
    let mut v = load(record_dir);
    v["more"] = json!(v["more"].as_u64().unwrap_or(0).saturating_add(n));
    let _ = crate::policy::write_durable(&record_dir.join(RECORD), v.to_string().as_bytes());
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_notice_is_on_unless_exactly_0() {
        let eval = |pairs: &[(&str, &str)]| {
            vmmate_switches::CRASH_NOTICE.on_in(|k| {
                pairs
                    .iter()
                    .find(|&&(pk, _)| pk == k)
                    .map(|&(_, v)| v.to_string())
            })
        };
        assert!(eval(&[]), "on since the all-on build");
        assert!(eval(&[("VMMATE_CRASH_NOTICE", "1")]));
        assert!(!eval(&[("VMMATE_CRASH_NOTICE", "0")]), "the kill switch");
    }

    use super::*;

    /// A fault at exit, by the rule's facts.
    const READY: Facts = Facts {
        ready_before_fault: true,
        visible_windows: Some(0),
        own_program: Some(true),
        launch_down: Some(true),
        already_noticed: false,
    };
    /// (1) a crash at start: the launch never showed a window.
    const NOT_READY: Facts = Facts {
        ready_before_fault: false,
        ..READY
    };
    /// (2) a crash with a window up.
    const WINDOW_UP: Facts = Facts {
        visible_windows: Some(1),
        ..READY
    };
    /// (3) another process's fault, no window up.
    const OTHER_PROCESS: Facts = Facts {
        own_program: Some(false),
        ..READY
    };

    #[test]
    fn a_fault_at_exit_is_silent_and_each_condition_alone_makes_a_notice() {
        assert_eq!(decide(&READY), (Verdict::Silent, "at_exit"));
        // whatever became of the launch
        for launch_down in [None, Some(false)] {
            let f = Facts {
                launch_down,
                ..READY
            };
            assert_eq!(decide(&f), (Verdict::Silent, "at_exit"));
        }
        assert_eq!(decide(&NOT_READY), (Verdict::Notice, "not_ready"));
        assert_eq!(decide(&WINDOW_UP), (Verdict::Notice, "window_up"));
        assert_eq!(decide(&OTHER_PROCESS), (Verdict::Notice, "other_process"));
        // a helper dying under a live window: the window is named first
        let f = Facts {
            visible_windows: Some(2),
            ..OTHER_PROCESS
        };
        assert_eq!(decide(&f), (Verdict::Notice, "window_up"));
    }

    #[test]
    fn what_could_not_be_found_out_never_makes_a_fault_silent() {
        let f = Facts {
            visible_windows: None,
            ..READY
        };
        assert_eq!(decide(&f), (Verdict::Notice, "windows_unknown"));
        let f = Facts {
            own_program: None,
            ..READY
        };
        assert_eq!(decide(&f), (Verdict::Notice, "process_unknown"));
    }

    #[test]
    fn a_notice_needs_the_launch_to_have_gone_down() {
        // The notice says the program closed. Another process's fault (a helper, a renderer
        // child the program recovers from) and every other fault that is not one at exit: while
        // the launch lives nothing is decided, a launch that lives through the watcher's wait
        // gets a record only, and one that ends or loses its last window gets the notice.
        let unknown = Facts {
            own_program: None,
            ..READY
        };
        for f in [OTHER_PROCESS, WINDOW_UP, NOT_READY, unknown] {
            let (_, why) = decide(&f);
            let living = Facts {
                launch_down: None,
                ..f
            };
            assert_eq!(decide(&living), (Verdict::Pending, why));
            let lived = Facts {
                launch_down: Some(false),
                ..f
            };
            assert_eq!(decide(&lived), (Verdict::Recorded, why));
            assert_eq!(decide(&f), (Verdict::Notice, why));
        }
        // gone down: it ended, or it had a window at the fault and shows none now
        assert!(went_down(true, Some(0), None));
        assert!(went_down(true, None, None));
        assert!(went_down(false, Some(2), Some(0)));
        assert!(!went_down(false, Some(2), Some(1)));
        assert!(
            !went_down(false, Some(2), None),
            "an unread list says nothing"
        );
        assert!(
            !went_down(false, Some(0), Some(0)),
            "it had no window to lose"
        );
        assert!(!went_down(false, None, Some(0)));
    }

    #[test]
    fn one_notice_per_launch_and_a_fault_at_exit_stays_silent_after_it() {
        let noticed = Facts {
            already_noticed: true,
            ..READY
        };
        assert_eq!(decide(&noticed), (Verdict::Silent, "at_exit"));
        for f in [NOT_READY, WINDOW_UP, OTHER_PROCESS] {
            let again = Facts {
                already_noticed: true,
                ..f
            };
            assert_eq!(decide(&again).0, Verdict::Logged, "{f:?}");
            // and a fault the launch lived through stays a record
            let lived = Facts {
                launch_down: Some(false),
                ..again
            };
            assert_eq!(decide(&lived).0, Verdict::Recorded, "{f:?}");
        }
    }

    const EXE: &str = "C:\\apps\\tg\\Telegram.exe";
    const OWN: &str = "vmmate crash report\r\nProcess: 0120 C:\\apps\\tg\\Telegram.exe\r\n";
    const OTHER: &str = "vmmate crash report\r\nProcess: 0144 C:\\apps\\tg\\Updater.exe\r\n";
    /// What engine patch 0195 leaves when winedbg could not attach.
    const FAILED: &str =
        "vmmate crash report\r\nProcess: 0120 unknown\r\nRun: -\r\nAttach: failed\r\n";
    const FAILED_OTHER: &str = "vmmate crash report\r\nProcess: 0144 C:\\apps\\tg\\Updater.exe\r\nRun: -\r\nAttach: failed\r\n";

    /// A fault at exit as the watcher sees it: ready long before, no window left at the read,
    /// the program gone by then, no report, a normal end.
    const AT_EXIT: Evidence = Evidence {
        ready_at_ms: Some(1_000),
        fault_at_ms: 9_000,
        exe: EXE,
        windows: Some(0),
        running_after_read: false,
        report: None,
        ended: Some(End::Code(0)),
        already_noticed: false,
    };

    fn verdict(e: &Evidence) -> (Verdict, &'static str) {
        decide(&facts(e))
    }

    #[test]
    fn the_evidence_of_a_fault_at_exit_is_silent() {
        assert_eq!(verdict(&AT_EXIT), (Verdict::Silent, "at_exit"));
        // a launcher that handed off (Telegram): no exit code, so only the fixed glue's report
        // that winedbg could not attach shows the app ended by itself
        assert!(attach_failed(FAILED) && !names_program(FAILED));
        assert!(!attach_failed(OWN) && names_program(OWN));
        for ended in [End::Code(0), End::HandedOff] {
            let e = Evidence {
                report: Some(FAILED),
                ended: Some(ended),
                ..AT_EXIT
            };
            assert_eq!(verdict(&e), (Verdict::Silent, "at_exit"), "{ended:?}");
        }
    }

    #[test]
    fn a_fault_while_the_controller_stops_the_launch_is_silent() {
        // the person's Quit: no window left, the launch stopped by the controller, no report
        let e = Evidence {
            ended: Some(End::Stopped),
            ..AT_EXIT
        };
        assert_eq!(verdict(&e), (Verdict::Silent, "at_exit"));
        // with a window still up at the fault it is no fault at exit
        let e = Evidence {
            windows: Some(1),
            ..e
        };
        assert_eq!(verdict(&e), (Verdict::Notice, "window_up"));
    }

    #[test]
    fn a_program_hidden_in_the_tray_is_silent_a_known_gap() {
        // Ready, no visible window at all (owned dialogs count, see the window test), its own
        // program, the debugger attached and held it: the rule cannot tell a program living in
        // the notification area from one on its way out (the controller has no list of tray
        // icons), so its fault is recorded and nothing shows, even though the debugger then
        // ends the program.
        let e = Evidence {
            report: Some(OWN),
            running_after_read: true,
            ended: None,
            ..AT_EXIT
        };
        assert_eq!(verdict(&e), (Verdict::Silent, "at_exit"));
        let e = Evidence {
            ended: Some(End::Code(5)),
            ..e
        };
        assert_eq!(verdict(&e), (Verdict::Silent, "at_exit"));
    }

    #[test]
    fn another_processes_fault_is_a_notice_only_when_the_launch_goes_down() {
        // the report names another process and the launch lives: pending, then a record only
        let living = Evidence {
            windows: Some(1),
            running_after_read: true,
            report: Some(OTHER),
            ended: None,
            ..AT_EXIT
        };
        let mut f = facts(&living);
        assert_eq!(f.own_program, Some(false));
        assert_eq!(decide(&f), (Verdict::Pending, "window_up"));
        f.launch_down = Some(went_down(false, Some(1), Some(1)));
        assert_eq!(decide(&f), (Verdict::Recorded, "window_up"));
        // it took the launch's last window with it, or the launch ended: the notice
        f.launch_down = Some(went_down(false, Some(1), Some(0)));
        assert_eq!(decide(&f), (Verdict::Notice, "window_up"));
        f.launch_down = Some(went_down(true, Some(1), None));
        assert_eq!(decide(&f), (Verdict::Notice, "window_up"));
        // the same with no window up at the fault (the launch's window was gone already)
        let e = Evidence {
            windows: Some(0),
            ..living
        };
        assert_eq!(verdict(&e), (Verdict::Pending, "other_process"));
        let e = Evidence {
            ended: Some(End::Code(0)),
            ..e
        };
        assert_eq!(verdict(&e), (Verdict::Notice, "other_process"));
        // a process that ended before the debugger was up, named by the report: not the launch's
        let e = Evidence {
            report: Some(FAILED_OTHER),
            ended: None,
            running_after_read: true,
            ..AT_EXIT
        };
        assert_eq!(verdict(&e), (Verdict::Pending, "other_process"));
    }

    #[test]
    fn the_evidence_of_every_other_fault_is_a_notice_once_the_launch_is_down() {
        // (1) the fault came before the first window, or there never was one
        for ready_at_ms in [None, Some(9_001)] {
            let e = Evidence {
                ready_at_ms,
                ..AT_EXIT
            };
            assert_eq!(verdict(&e), (Verdict::Notice, "not_ready"));
        }
        // (2) a window is up. With a report the debugger holds the program, so the launch
        // still lives: pending until the debugger has ended it
        let e = Evidence {
            windows: Some(1),
            running_after_read: true,
            report: Some(OWN),
            ended: None,
            ..AT_EXIT
        };
        assert_eq!(verdict(&e), (Verdict::Pending, "window_up"));
        let e = Evidence {
            ended: Some(End::Code(5)),
            ..e
        };
        assert_eq!(verdict(&e), (Verdict::Notice, "window_up"));
        let e = Evidence {
            windows: Some(1),
            ..AT_EXIT
        };
        assert_eq!(verdict(&e), (Verdict::Notice, "window_up"));
        // the list could not be read
        let e = Evidence {
            windows: None,
            ..AT_EXIT
        };
        assert_eq!(verdict(&e), (Verdict::Notice, "windows_unknown"));
        // a report, but the program was gone when the list was read: the debugger let go of it
        // (or ended it) first, so an empty list says nothing about the moment of the fault
        let e = Evidence {
            report: Some(OWN),
            running_after_read: false,
            ..AT_EXIT
        };
        assert_eq!(verdict(&e), (Verdict::Notice, "windows_unknown"));
        // a failed attach held nothing: there the late list counts, as without a report
        let e = Evidence {
            report: Some(FAILED),
            running_after_read: false,
            windows: Some(1),
            ..AT_EXIT
        };
        assert_eq!(verdict(&e), (Verdict::Notice, "window_up"));
        // no report and the end is no normal one: a crash's exit code, a signal, an end nobody
        // recorded, or a handed-off app gone with no exit code and no word from winedbg
        for ended in [
            End::Code(5),
            End::Code(0xC000_0005),
            End::Unknown,
            End::HandedOff,
        ] {
            let e = Evidence {
                ended: Some(ended),
                ..AT_EXIT
            };
            assert_eq!(
                verdict(&e),
                (Verdict::Notice, "process_unknown"),
                "{ended:?}"
            );
        }
        // a launch still running when the wait for the report was over
        let e = Evidence {
            ended: None,
            ..AT_EXIT
        };
        assert_eq!(verdict(&e), (Verdict::Pending, "process_unknown"));
        // once per launch
        let e = Evidence {
            windows: Some(1),
            already_noticed: true,
            ..AT_EXIT
        };
        assert_eq!(verdict(&e), (Verdict::Logged, "window_up"));
    }

    #[test]
    fn visible_top_level_windows_of_the_helper_list() {
        let w = json!([
            {"hwnd": 1, "visible": true, "parent": 0},
            {"hwnd": 2, "visible": false, "parent": 0},
            {"hwnd": 3, "visible": true, "parent": 1},
            {"hwnd": 4, "visible": true, "parent": null},
            {"hwnd": 5}
        ]);
        // an owned window (parent = its owner in the helper's list) is on screen and counts
        assert_eq!(visible_top_level(&w), 4);
        // a VB6 program: its owner window is hidden, its form is owned and visible
        let vb6 = json!([
            {"hwnd": 10, "visible": false, "parent": 0, "class": "ThunderRT6Main"},
            {"hwnd": 11, "visible": true, "parent": 10, "class": "ThunderRT6FormDC"}
        ]);
        assert_eq!(visible_top_level(&vb6), 1);
        // a program in the tray with one of its dialogs open is not hidden
        let tray_dialog = json!([
            {"hwnd": 1, "visible": true, "parent": 0, "class": "Shell_TrayWnd"},
            {"hwnd": 20, "visible": false, "parent": 0, "class": "AppHidden"},
            {"hwnd": 21, "visible": true, "parent": 20, "class": "#32770"}
        ]);
        assert_eq!(visible_top_level(&tray_dialog), 1);
        // the environment's desktop and taskbar are nobody's windows
        let shell = json!([
            {"hwnd": 1, "visible": true, "parent": 0, "class": "Shell_TrayWnd"},
            {"hwnd": 2, "visible": true, "parent": 0, "class": "Progman"},
            {"hwnd": 3, "visible": true, "parent": 0, "class": "#32769"}
        ]);
        assert_eq!(visible_top_level(&shell), 0);
        let app = json!([
            {"hwnd": 1, "visible": true, "parent": 0, "class": "Progman"},
            {"hwnd": 2, "visible": true, "parent": 0, "class": "Qt6112QWindowIcon"}
        ]);
        assert_eq!(visible_top_level(&app), 1);
        assert_eq!(visible_top_level(&json!([])), 0);
        assert_eq!(visible_top_level(&json!(null)), 0);
        assert_eq!(visible_top_level(&json!({"windows": []})), 0);
    }

    const REPORT: &str = "vmmate crash report\r\nProcess: 0120 C:\\apps\\tg\\Telegram.exe\r\nRun: -\r\nUnhandled exception: page fault\r\n";

    #[test]
    fn a_report_is_the_launchs_program_by_its_path() {
        assert_eq!(report_process(REPORT), Some("C:\\apps\\tg\\Telegram.exe"));
        assert!(same_program(REPORT, "C:\\apps\\tg\\Telegram.exe"));
        assert!(same_program(REPORT, "c:/APPS/tg/telegram.exe"));
        assert!(!same_program(REPORT, "C:\\apps\\tg\\Updater.exe"));
        assert!(!same_program(REPORT, "C:\\other\\Telegram.exe"));
        assert!(!same_program("Unhandled exception\n", "C:\\a.exe"));
        assert!(!same_program("Process: 0120\r\n", "0120"));
        assert!(!same_program("Process: \r\n", ""));
        assert_eq!(program_name("C:\\apps\\tg\\Telegram.exe"), "Telegram.exe");
        assert_eq!(program_name("a\u{7}b.exe"), "ab.exe");
        assert_eq!(program_name(&"x".repeat(200)).len(), 80);
    }

    const LINE: &[u8] = b"wine: Unhandled page fault on read access to 0000000000000018 at address 000000014669C325 (thread 0094), starting debugger...\n";

    #[test]
    fn the_tap_keeps_fault_lines_only_and_is_bounded() {
        let t = Tap::default();
        assert!(!t.offer_at(
            b"0024:fixme:kernelbase:AppPolicyGetProcessTerminationMethod\n",
            1
        ));
        assert!(!t.offer_at(b"", 1));
        assert!(!t.has_pending());
        assert!(t.offer_at(LINE, 42));
        assert!(t.has_pending());
        let f = t.take().unwrap();
        assert_eq!(f.at_ms, 42);
        assert!(f.line.starts_with("wine: Unhandled page fault") && !f.line.ends_with('\n'));
        assert!(t.take().is_none());
        // a long line is cut, a crash loop is counted
        let mut long = vec![b'a'; 5000];
        long.extend_from_slice(NEEDLE);
        assert!(t.offer_at(&long, 1));
        assert_eq!(t.take().unwrap().line.len(), LINE_KEEP);
        for i in 0..(MAX_PENDING as u64 + 3) {
            assert!(t.offer_at(LINE, i));
        }
        assert_eq!(t.take_dropped(), 3);
        assert_eq!(t.take_dropped(), 0, "counted once");
        let mut n = 0;
        while t.take().is_some() {
            n += 1;
        }
        assert_eq!(n, MAX_PENDING);
    }

    #[test]
    fn a_fault_line_wakes_the_watcher() {
        let mut seen = 0;
        wait(&mut seen, Duration::from_millis(1)); // bring `seen` up to date
        let t = Tap::default();
        assert!(t.offer_at(LINE, 1));
        let before = seen;
        let t0 = std::time::Instant::now();
        wait(&mut seen, Duration::from_secs(20));
        assert!(seen > before, "the offer bumped the wake count");
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "no wait for the limit"
        );
    }

    fn dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("vmm-crashnotice-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    fn entry(verdict: Verdict, why: &'static str, at_ms: u64) -> Entry {
        Entry {
            fault: Fault {
                at_ms,
                line: "wine: Unhandled page fault (thread 0094), starting debugger...".into(),
            },
            facts: READY,
            verdict,
            why,
            report: None,
            details: PathBuf::from("/runs/r/record/engine.log"),
        }
    }

    #[test]
    fn the_record_lists_every_fault_and_holds_at_most_one_notice() {
        let d = dir("record");
        assert!(notice_of(&d).is_none());
        // a fault at exit: listed, no notice
        assert_eq!(
            append(&d, "r1", "App.exe", &entry(Verdict::Silent, "at_exit", 10)),
            Verdict::Silent
        );
        assert!(notice_of(&d).is_none());
        assert_eq!(load(&d)["faults"].as_array().unwrap().len(), 1);
        // the first notice is the launch's
        assert_eq!(
            append(
                &d,
                "r1",
                "App.exe",
                &entry(Verdict::Notice, "window_up", 20)
            ),
            Verdict::Notice
        );
        let n = notice_of(&d).expect("a notice");
        assert_eq!(n["run"], "r1");
        assert_eq!(n["program"], "App.exe");
        assert_eq!(n["at_ms"], 20);
        assert_eq!(n["details"], "/runs/r/record/engine.log");
        // a second one is recorded as logged, and the notice stays the first
        assert_eq!(
            append(
                &d,
                "r1",
                "App.exe",
                &entry(Verdict::Notice, "window_up", 30)
            ),
            Verdict::Logged
        );
        assert_eq!(notice_of(&d).unwrap()["at_ms"], 20);
        let v = load(&d);
        let faults = v["faults"].as_array().unwrap();
        assert_eq!(faults.len(), 3);
        assert_eq!(faults[0]["verdict"], "silent");
        assert_eq!(faults[1]["verdict"], "notice");
        assert_eq!(faults[2]["verdict"], "logged");
        assert_eq!(
            faults.iter().filter(|f| f["verdict"] == "notice").count(),
            1
        );
        // a crash loop is bounded
        for i in 0..(MAX_LISTED as u64 + 5) {
            append(
                &d,
                "r1",
                "App.exe",
                &entry(Verdict::Logged, "window_up", 100 + i),
            );
        }
        let v = load(&d);
        assert_eq!(v["faults"].as_array().unwrap().len(), MAX_LISTED);
        assert_eq!(v["more"], 8);
        // a record that does not parse counts as empty
        std::fs::write(d.join(RECORD), b"{not json").unwrap();
        assert!(notice_of(&d).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}
