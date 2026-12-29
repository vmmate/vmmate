//! The controller's side of the crash notice (crashnotice.rs, docs/designs/crash-notice.md;
//! `VMMATE_CRASH_NOTICE=1`, default off): which launches are armed, the watcher that handles
//! their fault lines, and the notice `status` carries.
//!
//! A launch is armed only while a watcher runs in this controller (the resident controller,
//! `vmmate mcp`): an in-process `vmmate call` has nobody to decide, so its launches keep
//! winedbg's dialog as with the switch off.
//!
//! What the watcher does for one fault line, holding no lock of the runtime meanwhile:
//! 1. reads the environment's window list at once (the same list `launch` and `close` use),
//!    for every fault line that came before it waits on any of them; an environment whose
//!    wineserver is gone has no windows, and none is started to ask;
//! 2. waits for the fault's crash report (winedbg attached: the process is held until the
//!    report is done) or for the launch's end (the program was on its way out and ended before
//!    the debugger was up: winedbg writes nothing then);
//! 3. decides ([`crate::crashnotice::decide`]). A fault at exit is recorded at once. Any other
//!    fault is a notice only when the launch has gone down (the notice says the program
//!    closed): while the launch lives the fault waits, looked at once a second, and after
//!    [`FOLLOW_WAIT`] it is recorded only. The launch's one notice is kept for `status` and
//!    wakes the menu-bar app.
//!
//! The window list is evidence only when it was read while the faulting process could not have
//! taken its windows down since the fault: with a report, the launch must still have been
//! running after the read (the debugger held it); without one, the program ended by itself
//! within the debugger's start, which is an exit under way, and what it shows afterwards is
//! what is left of it. Anything else counts as unknown, and unknown is never silent.

use super::*;
use crate::crashnotice::{self as cn, End, Entry, Evidence, Fault, Tap, Verdict};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::AtomicUsize;

/// How long a fault waits for its crash report while the launch lives (winedbg's start, its
/// attach and the report's first lines; the report is created at the attach).
const REPORT_WAIT: Duration = Duration::from_secs(10);
/// After the launch's own program has ended: how long a report may still appear (a debugger
/// that attached created it before the program could end; this covers the file system).
const GONE_GRACE: Duration = Duration::from_millis(700);
const POLL: Duration = Duration::from_millis(100);
/// A report counts as written once its length stayed the same this long (or after the limit).
const STABLE: Duration = Duration::from_millis(400);
const STABLE_LIMIT: Duration = Duration::from_secs(20);
/// Fault lines decided per launch; later ones are counted only (the line is guest-written: a
/// program printing it in a loop costs a window read and a wait each time otherwise).
const MAX_DECIDED: u32 = 6;
/// How long a fault that is not one at exit waits for its launch to go down (the debugger ends
/// a crashed program once its report is written; a program that lives on was not closed).
const FOLLOW_WAIT: Duration = Duration::from_secs(10);
/// How often the watcher looks whether its armed launches are over (for a handed-off launch
/// that is a walk of the process list).
const FORGET_EVERY: Duration = Duration::from_secs(10);
/// How long the watcher looks for the first window of an armed launch that showed none by the
/// end of its launch call, and how often: one window list read of its environment each time.
const LOOK_FOR: Duration = Duration::from_secs(180);
const LOOK_EVERY: Duration = Duration::from_millis(900);
/// How long one look read waits for the environment's helper: a miss is tried again later (the
/// fault reads wait the helper's full time).
const LOOK_READ: Duration = Duration::from_secs(1);
/// How long the last look read waits ([`LAST_LOOK`]): a fault line that comes during a look
/// waits for it, from any environment (one watcher thread), so it stays well under 5 s.
const LAST_LOOK_READ: Duration = Duration::from_secs(4);
/// The most the misses double the wait between look reads (900 ms << 5: about 29 s). The look
/// after the last step is the last one ([`LAST_LOOK`]): the watcher stops looking for this
/// launch whatever it gets.
const LOOK_BACKOFF_MAX: u32 = 5;

/// How a window list read of the watcher waits for the environment's helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsLimit {
    /// The longest wait for the helper's answer (a helper that does not answer is ended).
    pub wait: Duration,
    /// Only an idle pooled helper: none free fails at once, and no helper is started.
    pub idle_only: bool,
}

/// A fault's read: the helper's full time, any helper.
const FAULT_READ: WindowsLimit = WindowsLimit {
    wait: HELPER_TIMEOUT,
    idle_only: false,
};
/// A first-window look: short, and only through a helper that is free.
const LOOK: WindowsLimit = WindowsLimit {
    wait: LOOK_READ,
    idle_only: true,
};
/// The look after the back-off's last step, the last for the launch: a longer wait for a helper
/// slower than [`LOOK_READ`], still only through a free one (a start can wait up to
/// `HELPER_TIMEOUT`). A helper that is never free or always slower leaves the launch not ready.
const LAST_LOOK: WindowsLimit = WindowsLimit {
    wait: LAST_LOOK_READ,
    idle_only: true,
};

/// An armed launch, by environment.
#[derive(Clone)]
pub(super) struct Job {
    run: String,
    record: PathBuf,
    record_file: PathBuf,
    engine_log: PathBuf,
    dir: PathBuf,
    exe: String,
    tap: Arc<Tap>,
    ready_at_ms: Option<u64>,
    decided: u32,
    /// Until when the watcher looks for its first window (None: it stopped looking).
    look_until: Option<Instant>,
    /// When the watcher last read its environment's window list for that.
    looked_at: Option<Instant>,
    /// Look reads in a row that got no list (a helper that did not answer within
    /// [`LOOK_READ`]): each doubles the wait before the next one.
    look_misses: u32,
    /// When it was armed (Unix ms): only a window list read that started later makes it ready.
    armed_ms: u64,
}

/// A fault line, with what was read of its launch right after it came.
struct Seen {
    id: String,
    job: Job,
    fault: Fault,
    /// Visible windows at the read (None: the list could not be read).
    windows: Option<usize>,
    /// The launch's program still ran after that read.
    running_after_read: bool,
}

/// A fault that is not one at exit, of a launch that lived when it was looked at.
struct Follow {
    id: String,
    job: Job,
    entry: Entry,
    /// The window count read right after the fault line.
    windows_at_fault: Option<usize>,
    until: Instant,
}

static JOBS: Mutex<BTreeMap<String, Job>> = Mutex::new(BTreeMap::new());
/// Faults whose launch is being watched ([`Runtime::crash_watch_follow`]).
static FOLLOWS: Mutex<Vec<Follow>> = Mutex::new(Vec::new());
/// The notice of an environment's last armed launch, kept after the live entry is reaped.
static NOTICES: Mutex<BTreeMap<String, Value>> = Mutex::new(BTreeMap::new());
static WATCHERS: AtomicUsize = AtomicUsize::new(0);

/// Whether a watcher runs in this process.
fn watching() -> bool {
    WATCHERS.load(Ordering::SeqCst) > 0
}

/// Whether a launch with these options is armed: the switch, a person's launch, and a watcher
/// to decide. An armed launch runs with winedbg's dialogs off.
pub(super) fn armed(opts: &RunOptions) -> bool {
    persons(opts) && cn::on() && watching()
}

/// A person's launch: the menu-bar app's Open (`crash_dialog`) or an app's own launcher
/// (`crash_notice`, `vmmate apps open`).
fn persons(opts: &RunOptions) -> bool {
    opts.crash_dialog || opts.crash_notice
}

/// The notice `status` carries for environment `id` (None with the switch off).
pub(super) fn notice_for(id: &str) -> Option<Value> {
    if !cn::on() {
        return None;
    }
    lk(&NOTICES).get(id).cloned()
}

/// Whether the launch's own program still runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Launch {
    Running,
    Ended(End),
}

/// How a run that is over ended, from its record.
fn end_of(rec: &crate::run::RunRecord) -> End {
    match (rec.state, rec.exit_code) {
        (RunState::Exited, Some(code)) => End::Code(code),
        // no exit code: a handed-off launch whose app is gone, or a signal
        (RunState::Exited, None) => {
            let handed_off = rec
                .events
                .iter()
                .rev()
                .find(|e| e.kind == "exited")
                .is_some_and(|e| e.detail["noticed"] == "handed_off_app_gone");
            if handed_off {
                End::HandedOff
            } else {
                End::Unknown
            }
        }
        (RunState::Stopping | RunState::Quiesced, _) => End::Stopped,
        _ => End::Unknown,
    }
}

impl Runtime {
    /// What the watcher keeps of an armed launch (made before the launch goes into `live`).
    pub(super) fn crash_watch_job(
        run: &Run,
        dir: &Path,
        tap: Arc<Tap>,
        ready_at_ms: Option<u64>,
    ) -> Job {
        Job {
            run: run.rec.id.clone(),
            record: run.dirs.record.clone(),
            record_file: run.dirs.record_file(),
            engine_log: run.dirs.engine_log(),
            dir: dir.to_path_buf(),
            exe: run.rec.exe.clone(),
            tap,
            ready_at_ms,
            decided: 0,
            look_until: Some(Instant::now() + LOOK_FOR),
            looked_at: None,
            look_misses: 0,
            armed_ms: now_ms(),
        }
    }

    /// A new armed launch of environment `id` is live (call it after the launch is in `live`:
    /// the watcher forgets a job whose launch it cannot find): its faults are the watcher's from
    /// now on (those its tap already holds too), and the environment's earlier notice is gone.
    pub(super) fn crash_watch_register(&self, id: &str, job: Job) {
        lk(&NOTICES).remove(id);
        lk(&JOBS).insert(id.to_string(), job);
        cn::wake();
    }

    /// The armed launch `run` of environment `id` showed its first window at `at_ms` (found
    /// after it was registered).
    pub(super) fn crash_watch_ready(&self, id: &str, run: &str, at_ms: u64) {
        if let Some(j) = lk(&JOBS).get_mut(id).filter(|j| j.run == run) {
            j.ready_at_ms.get_or_insert(at_ms);
        }
    }

    /// Environment `id`'s window list was read (every `windows` read: the launch's own, an
    /// agent's, the menu-bar app's Quit before it closes the windows, the watcher's): an armed
    /// launch that showed no window yet is ready from now on when the list has a visible one. A
    /// program whose first window comes after the launch returned is ready once anyone saw it
    /// (a person's close goes through such a read), not only within the launch's ready time.
    /// Only a read that started (`started_ms`) after the launch was armed counts: an earlier one
    /// may show the previous launch's window. The list does not say whose a window is, so any
    /// visible top-level window of the environment counts (as at the launch's own read).
    pub(super) fn crash_watch_saw(&self, id: &str, windows: &Value, started_ms: u64) {
        let mut jobs = lk(&JOBS);
        if let Some(j) = jobs
            .get_mut(id)
            .filter(|j| j.ready_at_ms.is_none() && started_ms >= j.armed_ms)
            && cn::visible_top_level(windows) > 0
        {
            j.ready_at_ms = Some(now_ms());
        }
    }

    /// The armed launches that showed no window by the end of their launch call: one window list
    /// read of the environment each, at most once per [`LOOK_EVERY`], until the first visible
    /// window (the read makes the launch ready, [`Runtime::crash_watch_saw`]), the launch's end,
    /// or [`LOOK_FOR`]. Without it a window that comes later and is closed by the person on the
    /// window itself, with nobody reading the list, leaves its fault at exit not ready. Nothing
    /// is read for a launch that is ready; no lock is held while a list is read. It runs after
    /// the pass's faults and stops as soon as a fault line waits (the fault's own read decides
    /// the notice and goes first); each read waits at most [`LOOK_READ`], and a read that got no
    /// list doubles the wait before the next one (up to [`LOOK_BACKOFF_MAX`] times), and then
    /// one last read is made ([`LAST_LOOK`], at most [`LAST_LOOK_READ`]), after which the launch
    /// is no longer looked at. A look read uses only an idle pooled helper, so it never waits for
    /// a helper's start; no free helper counts as a miss. A fault line of any environment that
    /// comes during a look read waits at most that read.
    fn crash_watch_look(&self, windows: &(dyn Fn(&str, WindowsLimit) -> Option<Value> + Sync)) {
        let now = Instant::now();
        let due: Vec<(String, Job)> = lk(&JOBS)
            .iter()
            .filter(|(_, j)| {
                let every = LOOK_EVERY * (1 << j.look_misses.min(LOOK_BACKOFF_MAX));
                j.ready_at_ms.is_none()
                    && j.look_until.is_some_and(|u| now < u)
                    && j.looked_at.is_none_or(|t| now.duration_since(t) >= every)
            })
            .map(|(id, j)| (id.clone(), j.clone()))
            .collect();
        for (id, job) in due {
            {
                let mut jobs = lk(&JOBS);
                if jobs.values().any(|j| j.tap.has_pending()) {
                    return;
                }
                match jobs.get_mut(&id).filter(|j| j.run == job.run) {
                    Some(j) => j.looked_at = Some(Instant::now()),
                    None => continue,
                }
            }
            if self.crash_launch(&id, &job) != Launch::Running {
                if let Some(j) = lk(&JOBS).get_mut(&id).filter(|j| j.run == job.run) {
                    j.look_until = None;
                }
                continue;
            }
            let last = job.look_misses >= LOOK_BACKOFF_MAX;
            let started_ms = now_ms();
            let read = windows(&id, if last { LAST_LOOK } else { LOOK });
            if let Some(w) = &read {
                self.crash_watch_saw(&id, w, started_ms);
            }
            if let Some(j) = lk(&JOBS).get_mut(&id).filter(|j| j.run == job.run) {
                match (&read, last) {
                    (_, true) => j.look_until = None,
                    (Some(_), false) => j.look_misses = 0,
                    (None, false) => j.look_misses += 1,
                }
            }
        }
    }

    /// Whether the launch of `job` (environment `id`) still runs, and how it ended. Reads only,
    /// except that with `VMMATE_STARTER_EXIT` on it may note a late hand-over via
    /// [`Runtime::note_late_handoff`] before reading (`status` and the reaper keep the run's
    /// exit transitions).
    fn crash_launch(&self, id: &str, job: &Job) -> Launch {
        if crate::starter::on() {
            let not_handed_off = lk(&self.live).get(id).is_some_and(|l| {
                l.run.rec.id == job.run
                        && !l.handed_off
                        // a launch being stopped is judged below
                        && matches!(l.run.rec.state, RunState::Spawning | RunState::Running)
            });
            if not_handed_off
                && matches!(
                    self.note_late_handoff(id, &job.dir),
                    // Running: an exit after this look is judged by the next one
                    Ok(StarterEnd::Undecided | StarterEnd::Running)
                )
            {
                return Launch::Running;
            }
        }
        let live_state = {
            let mut live = lk(&self.live);
            match live.get_mut(id).filter(|l| l.run.rec.id == job.run) {
                // reaped (or never there): the run's record says how it ended
                None => None,
                // over, or being stopped by the controller (a stopping run is Stopped)
                Some(l) if !matches!(l.run.rec.state, RunState::Spawning | RunState::Running) => {
                    return Launch::Ended(end_of(&l.run.rec));
                }
                Some(l) if !l.handed_off => {
                    return match l.child.try_wait() {
                        // the low byte of the Windows exit code: non-zero for a crash; no code:
                        // a signal ended it
                        Ok(Some(s)) => {
                            Launch::Ended(s.code().map_or(End::Unknown, |c| End::Code(c.into())))
                        }
                        _ => Launch::Running,
                    };
                }
                Some(_) => Some(()),
            }
        };
        if live_state.is_none() {
            let rec = std::fs::read(&job.record_file)
                .ok()
                .and_then(|b| serde_json::from_slice::<crate::run::RunRecord>(&b).ok());
            return Launch::Ended(match rec {
                Some(r) if !matches!(r.state, RunState::Spawning | RunState::Running) => end_of(&r),
                _ => End::Unknown,
            });
        }
        // a launcher that handed off: its app's processes (outside the live lock)
        let gone = crate::run::app_pids_in(&crate::policy::real_path(&job.dir), |e| {
            self.engine.owns_image(e)
        })
        .is_empty();
        if gone {
            Launch::Ended(End::HandedOff)
        } else {
            Launch::Running
        }
    }

    /// The window list the watcher reads for environment `id` (the helper's `windows`, as a
    /// `windows` call): `[]` when no wineserver runs there (none is started to ask), None when
    /// it cannot be read or the helper did not answer within `limit` (or, for a look, no helper
    /// was free). The caller holds the environment's gate as a read.
    pub fn crash_windows(&self, id: &str, limit: WindowsLimit) -> Option<Value> {
        let dir = self.meta(id).ok()?.dir;
        // also one that is shutting down: it holds its lock but takes no client, and has no window
        if !server_answers(&dir) {
            return Some(json!([]));
        }
        match self.windows_within(id, limit.wait, limit.idle_only) {
            Err(Error::NotRunning(_)) => Some(json!([])),
            r => r.ok(),
        }
    }

    /// Handle every fault line the armed launches hold. `windows` reads an environment's window
    /// list ([`Runtime::crash_windows`] through its gate); `stop` ends a wait early; with
    /// `forget` the launches that are over are dropped afterwards.
    pub fn crash_watch_scan(
        &self,
        windows: &(dyn Fn(&str, WindowsLimit) -> Option<Value> + Sync),
        stop: &(dyn Fn() -> bool + Sync),
        forget: bool,
    ) {
        let mut seen = VecDeque::new();
        loop {
            // every fault line that came is looked at first, then one at a time waited on
            self.crash_watch_observe(&mut seen, windows);
            if stop() {
                return;
            }
            let Some(s) = seen.pop_front() else { break };
            self.crash_watch_fault(s, &mut seen, windows, stop);
        }
        self.crash_watch_follow(windows);
        self.crash_watch_look(windows);
        if !forget {
            return;
        }
        // launches that are over and hold nothing more (their log is gone with every line in,
        // no fault line waits, no fault waits to see what becomes of the launch) are forgotten
        let followed: Vec<String> = lk(&FOLLOWS).iter().map(|f| f.job.run.clone()).collect();
        let done =
            |j: &Job| j.tap.is_closed() && !j.tap.has_pending() && !followed.contains(&j.run);
        let over: Vec<(String, Job)> = lk(&JOBS)
            .iter()
            .filter(|(_, j)| done(j))
            .map(|(id, j)| (id.clone(), j.clone()))
            .collect();
        for (id, j) in over {
            if self.crash_launch(&id, &j) == Launch::Running {
                continue;
            }
            let mut jobs = lk(&JOBS);
            if jobs.get(&id).is_some_and(|k| k.run == j.run && done(k)) {
                jobs.remove(&id);
            }
        }
    }

    /// Take every fault line the armed launches hold and read, for each, the window list and
    /// whether its launch still runs: at once, before any fault's wait for its report (a wait of
    /// up to [`REPORT_WAIT`] + [`STABLE_LIMIT`] must not make another fault's read late). No lock
    /// is held while a list is read.
    fn crash_watch_observe(
        &self,
        seen: &mut VecDeque<Seen>,
        windows: &(dyn Fn(&str, WindowsLimit) -> Option<Value> + Sync),
    ) {
        loop {
            let next = {
                let mut jobs = lk(&JOBS);
                jobs.iter_mut().find_map(|(id, j)| {
                    let f = j.tap.take()?;
                    j.decided += 1;
                    Some((id.clone(), j.clone(), f, j.tap.take_dropped()))
                })
            };
            let Some((id, job, fault, dropped)) = next else {
                return;
            };
            let undecided = dropped + u64::from(job.decided > MAX_DECIDED);
            if undecided > 0 {
                cn::count_more(&job.record, undecided);
            }
            if job.decided > MAX_DECIDED {
                continue;
            }
            let windows = windows(&id, FAULT_READ).map(|w| cn::visible_top_level(&w));
            let running_after_read = self.crash_launch(&id, &job) == Launch::Running;
            seen.push_back(Seen {
                id,
                job,
                fault,
                windows,
                running_after_read,
            });
        }
    }

    /// One fault, its window list already read ([`Runtime::crash_watch_observe`], which every
    /// poll here calls again for faults that come meanwhile): the wait for its report or its
    /// launch's end, then the decision.
    fn crash_watch_fault(
        &self,
        s: Seen,
        later: &mut VecDeque<Seen>,
        windows: &(dyn Fn(&str, WindowsLimit) -> Option<Value> + Sync),
        stop: &(dyn Fn() -> bool + Sync),
    ) {
        let Seen {
            id,
            job,
            fault,
            windows: read,
            running_after_read,
        } = s;
        let id = id.as_str();
        let job = &job;
        // the fault's report, or the launch's end
        let w = crate::crash::Window {
            since_ms: fault.at_ms,
            until_ms: None,
        };
        let first_report = || {
            crate::crash::collect(&job.dir, w, &job.record)
                .into_iter()
                .next()
        };
        let t0 = Instant::now();
        let mut ended: Option<(Instant, End)> = None;
        let mut report: Option<(String, String)> = None;
        while t0.elapsed() < REPORT_WAIT && !stop() {
            if report.is_none() {
                report = first_report();
            }
            if let Some((_, text)) = &report {
                // A report whose attach failed (the fixed glue's) holds nothing: the process
                // ended before the debugger was up, and what is open is how the launch ends,
                // unless the report names another program.
                let other = cn::names_program(text) && !cn::same_program(text, &job.exe);
                if !cn::attach_failed(text) || other {
                    break;
                }
            }
            match self.crash_launch(id, job) {
                Launch::Running => ended = None,
                Launch::Ended(end) => {
                    // how it ended is the latest read (a stop ends in a signal); the grace
                    // runs from the first
                    let since = ended.map_or_else(Instant::now, |(since, _)| since);
                    ended = Some((since, end));
                    if report.is_some() || since.elapsed() >= GONE_GRACE {
                        break;
                    }
                }
            }
            std::thread::sleep(POLL);
            self.crash_watch_observe(later, windows);
        }
        // a report is copied once winedbg has stopped writing it
        let report = report.map(|(name, mut text)| {
            let (t1, mut same_since) = (Instant::now(), Instant::now());
            while same_since.elapsed() < STABLE && t1.elapsed() < STABLE_LIMIT && !stop() {
                std::thread::sleep(POLL);
                self.crash_watch_observe(later, windows);
                match first_report() {
                    Some((n, t)) if n == name && t.len() != text.len() => {
                        text = t;
                        same_since = Instant::now();
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            let copy = crate::crash::copy_report(&job.record, &name, &text);
            (copy, text)
        });
        if stop() {
            // the controller is ending: nothing is decided on half the evidence (the engine
            // log keeps the fault line)
            return;
        }
        // with its report written, the debugger ends the crashed process (the dialog is off)
        ended = match self.crash_launch(id, job) {
            Launch::Running => None,
            Launch::Ended(end) => Some((Instant::now(), end)),
        };
        let facts = cn::facts(&Evidence {
            ready_at_ms: job.ready_at_ms,
            fault_at_ms: fault.at_ms,
            exe: &job.exe,
            windows: read,
            running_after_read,
            report: report.as_ref().map(|(_, text)| text.as_str()),
            ended: ended.map(|(_, end)| end),
            already_noticed: cn::notice_of(&job.record).is_some(),
        });
        let (verdict, why) = cn::decide(&facts);
        let details = report
            .as_ref()
            .map_or_else(|| job.engine_log.clone(), |(copy, _)| copy.clone());
        let entry = Entry {
            fault,
            facts,
            verdict,
            why,
            report: report.map(|(copy, _)| copy),
            details,
        };
        if verdict == Verdict::Pending {
            // not a fault at exit, and the launch lives: what becomes of it decides
            lk(&FOLLOWS).push(Follow {
                id: id.to_string(),
                job: job.clone(),
                entry,
                windows_at_fault: read,
                until: Instant::now() + FOLLOW_WAIT,
            });
            return;
        }
        self.crash_watch_record(id, job, &entry);
    }

    /// A decided fault goes into its launch's record; the launch's one notice is kept for
    /// `status` and wakes the menu-bar app.
    fn crash_watch_record(&self, id: &str, job: &Job, entry: &Entry) {
        let recorded = cn::append(&job.record, &job.run, &cn::program_name(&job.exe), entry);
        if recorded == Verdict::Notice
            && let Some(n) = cn::notice_of(&job.record)
        {
            // only while this launch is still the environment's armed one
            let current = lk(&JOBS).get(id).is_some_and(|j| j.run == job.run);
            if current {
                lk(&NOTICES).insert(id.to_string(), n);
                // a test never wakes the menu-bar app on this Mac
                if !cfg!(test) {
                    crate::apps::post_crash_notice(id);
                }
            }
        }
    }

    /// The faults that wait to see what becomes of their launch: a launch that ended, or lost
    /// its last visible window, gets its notice (it did close); one that lives through
    /// [`FOLLOW_WAIT`] gets a record only. No lock is held while a launch is looked at.
    fn crash_watch_follow(&self, windows: &(dyn Fn(&str, WindowsLimit) -> Option<Value> + Sync)) {
        let waiting = std::mem::take(&mut *lk(&FOLLOWS));
        let mut keep = Vec::new();
        for mut f in waiting {
            let ended = self.crash_launch(&f.id, &f.job) != Launch::Running;
            // the list is read only for a living launch that had a window to lose
            let had_window = f.windows_at_fault.is_some_and(|n| n > 0);
            let now = if !ended && had_window {
                windows(&f.id, FAULT_READ).map(|w| cn::visible_top_level(&w))
            } else {
                None
            };
            let down = cn::went_down(ended, f.windows_at_fault, now);
            if !down && Instant::now() < f.until {
                keep.push(f);
                continue;
            }
            f.entry.facts.launch_down = Some(down);
            f.entry.facts.already_noticed = cn::notice_of(&f.job.record).is_some();
            (f.entry.verdict, f.entry.why) = cn::decide(&f.entry.facts);
            self.crash_watch_record(&f.id, &f.job, &f.entry);
        }
        lk(&FOLLOWS).append(&mut keep);
    }
}

/// The watcher of a serving controller (the resident controller, `vmmate mcp`), made only with
/// the switch on. From [`CrashWatcher::announce`] to its drop, launches of this process are
/// armed: announce before the first call can arrive, then [`CrashWatcher::run`] on a thread.
pub struct CrashWatcher(());

impl CrashWatcher {
    pub fn announce() -> Self {
        WATCHERS.fetch_add(1, Ordering::SeqCst);
        CrashWatcher(())
    }

    /// Handle the armed launches' faults until `stop` says so: asleep until a fault line wakes
    /// it (it looks at `stop` once a second, and at once after [`crate::crashnotice::wake`]).
    pub fn run(
        self,
        rt: &Runtime,
        windows: &(dyn Fn(&str, WindowsLimit) -> Option<Value> + Sync),
        stop: &(dyn Fn() -> bool + Sync),
    ) {
        let mut seen = 0;
        let mut forgot = Instant::now();
        while !stop() {
            cn::wait(&mut seen, Duration::from_secs(1));
            if stop() {
                break;
            }
            let forget = forgot.elapsed() >= FORGET_EVERY;
            if forget {
                forgot = Instant::now();
            }
            rt.crash_watch_scan(windows, stop, forget);
        }
    }
}

impl Drop for CrashWatcher {
    fn drop(&mut self) {
        WATCHERS.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_is_armed_only_for_a_person_with_the_switch_on_and_a_watcher() {
        let person = RunOptions {
            crash_dialog: true,
            ..RunOptions::default()
        };
        // no watcher runs in a test process, and the switch is off: the dialog stays
        assert!(!watching());
        assert!(!armed(&person));
        assert!(!armed(&RunOptions::default()));
        assert!(notice_for("no-such-env").is_none());
        // a person's launch: the menu-bar app's Open, or an app's own launcher (Dock, Finder)
        let launcher = RunOptions {
            crash_notice: true,
            ..RunOptions::default()
        };
        assert!(persons(&person) && persons(&launcher));
        assert!(!persons(&RunOptions::default()));
        assert!(!armed(&launcher));
    }

    fn rec(state: &str, exit_code: Value, events: Value) -> crate::run::RunRecord {
        serde_json::from_value(json!({
            "id": "r", "env_id": "e", "engine": "x", "exe": "C:\\a.exe", "args": [],
            "state": state, "pgid": null, "leader_start": null, "created_ms": 1,
            "ended_ms": null, "exit_code": exit_code, "events": events
        }))
        .unwrap()
    }

    #[test]
    fn how_a_run_ended_is_read_from_its_record() {
        assert_eq!(end_of(&rec("exited", json!(0), json!([]))), End::Code(0));
        assert_eq!(end_of(&rec("exited", json!(5), json!([]))), End::Code(5));
        // a handed-off launch whose app is gone has no exit code; a signal has none either
        let gone = json!([
            {"at_ms": 1, "kind": "running", "detail": {}},
            {"at_ms": 2, "kind": "exited", "detail": {"code": 0, "noticed": "handed_off_app_gone"}}
        ]);
        assert_eq!(end_of(&rec("exited", json!(null), gone)), End::HandedOff);
        let signal = json!([{"at_ms": 2, "kind": "exited", "detail": {"signal": 9}}]);
        assert_eq!(end_of(&rec("exited", json!(null), signal)), End::Unknown);
        assert_eq!(end_of(&rec("exited", json!(null), json!([]))), End::Unknown);
        // the controller's stop
        assert_eq!(
            end_of(&rec("quiesced", json!(null), json!([]))),
            End::Stopped
        );
        assert_eq!(
            end_of(&rec("stopping", json!(null), json!([]))),
            End::Stopped
        );
        assert_eq!(
            end_of(&rec("abandoned", json!(null), json!([]))),
            End::Unknown
        );
    }

    /// One watched launch for the end-to-end tests: its own environment directory (no
    /// wineserver: the helper is the test's), its run record, registered as armed.
    struct Bed {
        id: String,
        root: PathBuf,
        dir: PathBuf,
        job: Job,
    }

    const FIXTURE: &str = "C:\\apps\\fx\\fixture.exe";

    /// The watcher's tables are the process's: tests that fill them run one at a time.
    fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
        static ONE: Mutex<()> = Mutex::new(());
        lk(&ONE)
    }

    fn bed(tag: &str, run_json: Value) -> Bed {
        let root = std::env::temp_dir().join(format!("vmm-cw-{tag}-{}", crate::env::new_id()));
        let dir = root.join("env");
        let record = root.join("run").join("record");
        std::fs::create_dir_all(dir.join(crate::crash::GUEST_DIR)).unwrap();
        std::fs::create_dir_all(&record).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let (dir, record) = (root.join("env"), root.join("run").join("record"));
        std::fs::write(record.join("run.json"), run_json.to_string()).unwrap();
        let id = format!("cw-{tag}-{}", crate::env::new_id());
        let job = Job {
            run: format!("run-{tag}"),
            record: record.clone(),
            record_file: record.join("run.json"),
            engine_log: record.join("engine.log"),
            dir: dir.clone(),
            exe: FIXTURE.into(),
            tap: Arc::new(Tap::default()),
            ready_at_ms: Some(1),
            decided: 0,
            look_until: None,
            looked_at: None,
            look_misses: 0,
            armed_ms: 0,
        };
        Bed { id, root, dir, job }
    }

    fn ended(exit_code: Value, noticed: Option<&str>) -> Value {
        let mut detail = json!({"code": exit_code});
        if let Some(n) = noticed {
            detail["noticed"] = json!(n);
        }
        json!({
            "id": "r", "env_id": "e", "engine": "x", "exe": FIXTURE, "args": [],
            "state": "exited", "pgid": null, "leader_start": null, "created_ms": 1,
            "ended_ms": 2, "exit_code": exit_code,
            "events": [{"at_ms": 2, "kind": "exited", "detail": detail}]
        })
    }

    const LINE: &[u8] = b"wine: Unhandled page fault on read access to 0000000000000008 at address 0000000140001000 (thread 0094), starting debugger...";

    impl Bed {
        /// The watcher handles one fault line of this launch, the helper answering `windows`.
        fn fault(&self, rt: &Runtime, windows: Value) -> Value {
            rt.crash_watch_register(&self.id, self.job.clone());
            assert!(self.job.tap.offer(LINE));
            let helper = |env: &str, _: WindowsLimit| (env == self.id).then(|| windows.clone());
            let mut seen = VecDeque::new();
            rt.crash_watch_observe(&mut seen, &helper);
            let s = seen.pop_front().expect("the fault line was seen");
            assert!(seen.is_empty());
            rt.crash_watch_fault(s, &mut seen, &helper, &|| false);
            let rec = cn::load(&self.job.record);
            let faults = rec["faults"].as_array().cloned().unwrap_or_default();
            assert_eq!(faults.len(), 1, "{rec}");
            faults[0].clone()
        }

        fn report(&self, text: &str) {
            let p = self
                .dir
                .join(crate::crash::GUEST_DIR)
                .join("20261112-230000-0120-fixture.exe.txt");
            std::fs::write(p, text).unwrap();
        }

        fn notice(&self) -> Option<Value> {
            lk(&NOTICES).get(&self.id).cloned()
        }
    }

    impl Drop for Bed {
        fn drop(&mut self) {
            lk(&JOBS).remove(&self.id);
            lk(&NOTICES).remove(&self.id);
            lk(&FOLLOWS).retain(|f| f.id != self.id);
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn end_to_end_a_fault_at_exit_is_recorded_and_shows_nothing() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-exit");
        // the fixture's --crash-on-close: no window left, the program ended by itself with 0,
        // no report (it ended before the debugger was up)
        let b = bed("exit", ended(json!(0), None));
        let f = b.fault(
            &rt,
            json!([{"hwnd": 1, "visible": true, "class": "Shell_TrayWnd"}]),
        );
        assert_eq!(
            (f["verdict"].as_str(), f["why"].as_str()),
            (Some("silent"), Some("at_exit")),
            "{f}"
        );
        assert!(b.notice().is_none());
        assert!(cn::notice_of(&b.job.record).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn end_to_end_a_crash_under_a_window_is_the_launchs_one_notice() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-up");
        // the fixture's --crash-after: its window was up at the fault, the crash ended it
        let b = bed("up", ended(json!(5), None));
        let f = b.fault(
            &rt,
            json!([{"hwnd": 7, "visible": true, "parent": 0, "class": "fx"}]),
        );
        assert_eq!(
            (f["verdict"].as_str(), f["why"].as_str()),
            (Some("notice"), Some("window_up")),
            "{f}"
        );
        let n = b.notice().expect("status carries it");
        assert_eq!(n["run"], json!(b.job.run));
        assert_eq!(n["program"], "fixture.exe");
        assert_eq!(n["details"], json!(b.job.engine_log));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn end_to_end_an_owned_window_is_a_window() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-owned");
        // a VB6 program: a hidden owner and its visible form, owned (the review's H1)
        let b = bed("owned", ended(json!(0), None));
        let f = b.fault(
            &rt,
            json!([
                {"hwnd": 10, "visible": false, "parent": 0, "class": "ThunderRT6Main"},
                {"hwnd": 11, "visible": true, "parent": 10, "class": "ThunderRT6FormDC"}
            ]),
        );
        assert_eq!(
            (f["verdict"].as_str(), f["why"].as_str()),
            (Some("notice"), Some("window_up")),
            "{f}"
        );
        assert!(b.notice().is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn end_to_end_a_handed_off_launch_needs_winedbgs_word() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-handoff");
        // a launcher that handed off: its app is gone and there is no exit code. Without a
        // report any death looks alike: a notice (the review's M1)
        let b = bed("handoff", ended(Value::Null, Some("handed_off_app_gone")));
        let f = b.fault(&rt, json!([]));
        assert_eq!(
            (f["verdict"].as_str(), f["why"].as_str()),
            (Some("notice"), Some("process_unknown")),
            "{f}"
        );
        drop(b);
        // with the fixed glue's report that winedbg could not attach: the app was on its way
        // out, silent; the report is the details
        let b = bed("handoff2", ended(Value::Null, Some("handed_off_app_gone")));
        b.report("vmmate crash report\r\nProcess: 0120 unknown\r\nRun: -\r\nAttach: failed\r\n");
        let f = b.fault(&rt, json!([]));
        assert_eq!(
            (f["verdict"].as_str(), f["why"].as_str()),
            (Some("silent"), Some("at_exit")),
            "{f}"
        );
        assert!(f["report"].is_string(), "{f}");
        assert!(b.notice().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn end_to_end_every_fault_line_is_looked_at_before_any_wait() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-order");
        let (a, b) = (
            bed("order-a", ended(json!(0), None)),
            bed("order-b", ended(json!(0), None)),
        );
        rt.crash_watch_register(&a.id, a.job.clone());
        rt.crash_watch_register(&b.id, b.job.clone());
        assert!(a.job.tap.offer(LINE) && b.job.tap.offer(LINE));
        let reads = Mutex::new(Vec::new());
        let t0 = Instant::now();
        let helper = |env: &str, _: WindowsLimit| {
            if env == a.id || env == b.id {
                lk(&reads).push((env.to_string(), t0.elapsed()));
            }
            Some(json!([]))
        };
        rt.crash_watch_scan(&helper, &|| false, false);
        let reads = lk(&reads).clone();
        assert_eq!(reads.len(), 2, "{reads:?}");
        // each fault waits GONE_GRACE for a report; both lists were read before the first wait
        assert!(reads.iter().all(|(_, at)| *at < GONE_GRACE), "{reads:?}");
        for x in [&a, &b] {
            assert_eq!(cn::load(&x.job.record)["faults"][0]["verdict"], "silent");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    impl Bed {
        /// The launch is in the runtime's \`live\` table in \`state\`, its program a stand-in
        /// process that keeps running until [\`Bed::unlive\`].
        #[allow(
            clippy::disallowed_methods,
            reason = "a stand-in app process, not an engine process"
        )]
        fn live(&mut self, rt: &Runtime, state: RunState) {
            let child = std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let mut run = Run::create(&rt.runs_root(), &self.id, "none", FIXTURE, &[]).unwrap();
            run.transition(RunState::Running, json!({})).unwrap();
            if state != RunState::Running {
                run.transition(state, json!({})).unwrap();
            }
            self.job = Runtime::crash_watch_job(&run, &self.dir, Arc::new(Tap::default()), Some(1));
            lk(&rt.live).insert(
                self.id.clone(),
                Live {
                    run,
                    child: Proc::Direct(Confined::from_child(child)),
                    handed_off: false,
                    starter_code: None,
                    starter_unclear: false,
                    exited_seen: None,
                    windowless: crate::starter::Windowless::default(),
                    hosted: false,
                    display: Display::Headless,
                    perfmode: None,
                    traced: false,
                    started_ms: 0,
                    steam_ok: false,
                    children_d3d12: false,
                    log_pump: engine_log_pipe(&self.root.join("engine.log")).unwrap().1,
                    adopted: None,
                    exit_mark: None,
                    beside: Vec::new(),
                },
            );
        }

        fn unlive(&self, rt: &Runtime) {
            let Some(mut l) = lk(&rt.live).remove(&self.id) else {
                return;
            };
            if let Proc::Direct(c) = &mut l.child {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    #[test]
    fn end_to_end_a_fault_during_the_controllers_stop_shows_nothing() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-stop");
        // the person's Quit: the controller stops the launch (its live entry says stopping,
        // its program still runs until the stop's signal), no window left
        let mut b = bed("stop", ended(json!(0), None));
        b.live(&rt, RunState::Stopping);
        let f = b.fault(&rt, json!([]));
        b.unlive(&rt);
        assert_eq!(
            (f["verdict"].as_str(), f["why"].as_str()),
            (Some("silent"), Some("at_exit")),
            "{f}"
        );
        assert!(b.notice().is_none());
        drop(b);
        // the same once the live entry is gone: the run's record still says stopping
        let mut rec = ended(Value::Null, None);
        rec["state"] = json!("stopping");
        rec["ended_ms"] = Value::Null;
        rec["events"] = json!([{"at_ms": 2, "kind": "stopping", "detail": {}}]);
        let b = bed("stop2", rec);
        let f = b.fault(&rt, json!([]));
        assert_eq!(
            (f["verdict"].as_str(), f["why"].as_str()),
            (Some("silent"), Some("at_exit")),
            "{f}"
        );
        assert!(b.notice().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn end_to_end_a_launch_that_lives_on_after_a_fault_is_recorded_only() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-lives");
        // the program's own fault under its window, and it lives on (it handled the
        // exception): pending while it runs, recorded only after the watcher's wait. This covers
        // the follow path; it passes without Verify 1's M4 change too (the next test covers that)
        let mut b = bed("lives", ended(json!(0), None));
        b.live(&rt, RunState::Running);
        b.report(&format!(
            "vmmate crash report\r\nProcess: 0120 {FIXTURE}\r\nRun: {}\r\n\r\nUnhandled exception: page fault\r\n",
            b.job.run
        ));
        rt.crash_watch_register(&b.id, b.job.clone());
        assert!(b.job.tap.offer(LINE));
        let up = json!([{"hwnd": 7, "visible": true, "parent": 0, "class": "fx"}]);
        let helper = |env: &str, _: WindowsLimit| (env == b.id).then(|| up.clone());
        let mut seen = VecDeque::new();
        rt.crash_watch_observe(&mut seen, &helper);
        let s = seen.pop_front().expect("the fault line was seen");
        rt.crash_watch_fault(s, &mut seen, &helper, &|| false);
        let faults = |b: &Bed| {
            cn::load(&b.job.record)["faults"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        };
        assert!(faults(&b).is_empty(), "pending while it lives");
        let following = || lk(&FOLLOWS).iter().filter(|f| f.id == b.id).count();
        assert_eq!(following(), 1);
        // still running with its window, within the wait: it keeps waiting
        rt.crash_watch_follow(&helper);
        assert_eq!(following(), 1);
        assert!(faults(&b).is_empty());
        // the wait is over and the program still runs with its window up
        for f in lk(&FOLLOWS).iter_mut().filter(|f| f.id == b.id) {
            f.until = Instant::now();
        }
        rt.crash_watch_follow(&helper);
        b.unlive(&rt);
        assert_eq!(following(), 0);
        let f = faults(&b);
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!(
            (f[0]["verdict"].as_str(), f[0]["why"].as_str()),
            (Some("recorded"), Some("window_up")),
            "{f:?}"
        );
        assert!(b.notice().is_none());
        assert!(cn::notice_of(&b.job.record).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn end_to_end_how_a_launch_ended_is_its_latest_reading() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-latest");
        // the stop's first moments: the live entry is gone and the record still says running
        // (an end the first poll cannot name), then it says stopping. The latest reading
        // decides (Verify 1's M4): silent, where the first one kept would be a notice
        let mut rec = ended(Value::Null, None);
        rec["state"] = json!("running");
        rec["ended_ms"] = Value::Null;
        rec["events"] = json!([]);
        let b = bed("latest", rec.clone());
        rec["state"] = json!("stopping");
        rec["events"] = json!([{"at_ms": 2, "kind": "stopping", "detail": {}}]);
        let file = b.job.record_file.clone();
        let later = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            let tmp = file.with_extension("tmp");
            std::fs::write(&tmp, rec.to_string()).unwrap();
            std::fs::rename(&tmp, &file).unwrap();
        });
        let f = b.fault(&rt, json!([]));
        later.join().unwrap();
        assert_eq!(
            (f["verdict"].as_str(), f["why"].as_str()),
            (Some("silent"), Some("at_exit")),
            "{f}"
        );
        assert!(b.notice().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn end_to_end_a_window_seen_after_the_launch_returned_makes_it_ready() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-late");
        // Telegram's immediate close (Mac check, take 1, close 4): its window came after the
        // launch's ready time; the harness (or the menu-bar app's Quit) read the window list,
        // closed the window, and the program faulted on its way out with exit code 0
        let up = json!([{"hwnd": 7, "visible": true, "parent": 0, "class": "Qt5QWindowIcon"}]);
        let mut b = bed("late", ended(json!(0), None));
        b.job.ready_at_ms = None;
        rt.crash_watch_register(&b.id, b.job.clone());
        // a list without a visible window (the shell, a hidden one) says nothing
        rt.crash_watch_saw(
            &b.id,
            &json!([{"hwnd": 1, "visible": true, "class": "Shell_TrayWnd"}]),
            u64::MAX,
        );
        rt.crash_watch_saw(
            &b.id,
            &json!([{"hwnd": 2, "visible": false, "parent": 0}]),
            u64::MAX,
        );
        assert_eq!(lk(&JOBS)[&b.id].ready_at_ms, None);
        rt.crash_watch_saw(&b.id, &up, u64::MAX);
        let at = lk(&JOBS)[&b.id]
            .ready_at_ms
            .expect("ready once its window was seen");
        // another environment's list changes nothing here, and a later list keeps the first time
        rt.crash_watch_saw("no-such-env", &up, u64::MAX);
        rt.crash_watch_saw(&b.id, &up, u64::MAX);
        assert_eq!(lk(&JOBS)[&b.id].ready_at_ms, Some(at));
        std::thread::sleep(Duration::from_millis(5));
        b.job = lk(&JOBS)[&b.id].clone();
        let f = b.fault(&rt, json!([]));
        assert_eq!(
            (f["verdict"].as_str(), f["why"].as_str()),
            (Some("silent"), Some("at_exit")),
            "{f}"
        );
        assert!(b.notice().is_none());
        drop(b);
        // never seen: a start-up failure as before, the notice
        let mut b = bed("late2", ended(json!(0), None));
        b.job.ready_at_ms = None;
        let f = b.fault(&rt, json!([]));
        assert_eq!(f["why"].as_str(), Some("not_ready"), "{f}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn end_to_end_the_watcher_finds_a_window_that_came_after_the_launch() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-look");
        // the common real case: a person opens an app from its icon, its window comes after the
        // launch call returned, they close it on the window itself (nobody reads the window
        // list), and the program faults on its way out
        let mut b = bed("look", ended(json!(0), None));
        b.live(&rt, RunState::Running);
        b.job.ready_at_ms = None;
        rt.crash_watch_register(&b.id, b.job.clone());
        let up = Mutex::new(json!([]));
        let reads = AtomicUsize::new(0);
        let helper = |env: &str, _: WindowsLimit| {
            if env == b.id {
                reads.fetch_add(1, Ordering::SeqCst);
            }
            Some(lk(&up).clone())
        };
        let scan = || rt.crash_watch_scan(&helper, &|| false, false);
        let ready = || lk(&JOBS)[&b.id].ready_at_ms;
        // no window yet: one read, not ready
        scan();
        assert_eq!((reads.load(Ordering::SeqCst), ready()), (1, None));
        // within the same second: no second read
        scan();
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        // the window comes: the next look makes the launch ready
        *lk(&up) = json!([{"hwnd": 7, "visible": true, "parent": 0, "class": "Qt5QWindowIcon"}]);
        std::thread::sleep(LOOK_EVERY);
        scan();
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert!(ready().is_some());
        // ready: nothing more is read
        std::thread::sleep(LOOK_EVERY);
        scan();
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        // closed on the window itself; the program faults on its way out and ends with 0
        *lk(&up) = json!([]);
        b.unlive(&rt);
        std::fs::write(&b.job.record_file, ended(json!(0), None).to_string()).unwrap();
        b.job = lk(&JOBS)[&b.id].clone();
        std::thread::sleep(Duration::from_millis(5));
        let f = b.fault(&rt, json!([]));
        assert_eq!(
            (f["verdict"].as_str(), f["why"].as_str()),
            (Some("silent"), Some("at_exit")),
            "{f}"
        );
        assert!(b.notice().is_none());
        drop(b);
        // a launch that is over is not looked at again, nor one past the bound
        let mut b = bed("look2", ended(json!(0), None));
        b.job.ready_at_ms = None;
        b.job.look_until = Some(Instant::now() + LOOK_FOR);
        rt.crash_watch_register(&b.id, b.job.clone());
        let before = reads.load(Ordering::SeqCst);
        let count = |env: &str, _: WindowsLimit| {
            if env == b.id {
                reads.fetch_add(1, Ordering::SeqCst);
            }
            Some(json!([]))
        };
        rt.crash_watch_scan(&count, &|| false, false);
        assert_eq!(
            lk(&JOBS)[&b.id].look_until,
            None,
            "its record says it ended"
        );
        let mut c = bed("look3", ended(json!(0), None));
        c.live(&rt, RunState::Running);
        c.job.ready_at_ms = None;
        c.job.look_until = Some(Instant::now());
        rt.crash_watch_register(&c.id, c.job.clone());
        let count_c = |env: &str, _: WindowsLimit| {
            if env == b.id || env == c.id {
                reads.fetch_add(1, Ordering::SeqCst);
            }
            Some(json!([]))
        };
        std::thread::sleep(LOOK_EVERY);
        rt.crash_watch_scan(&count_c, &|| false, false);
        c.unlive(&rt);
        assert_eq!(reads.load(Ordering::SeqCst), before);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_waiting_fault_line_is_read_before_any_look() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-first");
        // launch a has no window yet (the watcher looks for one); launch b has a fault line
        let mut a = bed("first-a", ended(json!(0), None));
        a.live(&rt, RunState::Running);
        a.job.ready_at_ms = None;
        rt.crash_watch_register(&a.id, a.job.clone());
        let b = bed("first-b", ended(json!(0), None));
        rt.crash_watch_register(&b.id, b.job.clone());
        assert!(b.job.tap.offer(LINE));
        let reads = Mutex::new(Vec::new());
        let helper = |env: &str, limit: WindowsLimit| {
            if env == a.id || env == b.id {
                lk(&reads).push((env.to_string(), limit));
            }
            Some(json!([]))
        };
        // a look of its own, while b's line waits: nothing is read
        rt.crash_watch_look(&helper);
        assert!(lk(&reads).is_empty());
        // a pass: b's fault is read (with the helper's full time) and decided before a's look,
        // which waits at most LOOK_READ and only for a free helper
        rt.crash_watch_scan(&helper, &|| false, false);
        let r = lk(&reads).clone();
        assert_eq!(
            r,
            vec![(b.id.clone(), FAULT_READ), (a.id.clone(), LOOK)],
            "{r:?}"
        );
        assert!(LOOK.idle_only && LOOK.wait == LOOK_READ && !FAULT_READ.idle_only);
        assert_eq!(cn::load(&b.job.record)["faults"][0]["verdict"], "silent");
        // a list that came from a read started before the launch was armed says nothing
        let armed = lk(&JOBS)[&a.id].armed_ms;
        let up = json!([{"hwnd": 7, "visible": true, "parent": 0, "class": "fx"}]);
        rt.crash_watch_saw(&a.id, &up, armed - 1);
        assert_eq!(lk(&JOBS)[&a.id].ready_at_ms, None);
        // a helper that does not answer in time: the next look waits twice as long
        let none = |env: &str, limit: WindowsLimit| {
            if env == a.id {
                lk(&reads).push((env.to_string(), limit));
            }
            None
        };
        lk(&reads).clear();
        std::thread::sleep(LOOK_EVERY);
        rt.crash_watch_scan(&none, &|| false, false);
        assert_eq!(lk(&reads).len(), 1);
        assert_eq!(lk(&JOBS)[&a.id].look_misses, 1);
        std::thread::sleep(LOOK_EVERY);
        rt.crash_watch_scan(&none, &|| false, false);
        assert_eq!(lk(&reads).len(), 1, "backed off");
        std::thread::sleep(LOOK_EVERY);
        rt.crash_watch_scan(&none, &|| false, false);
        assert_eq!(lk(&reads).len(), 2);
        assert_eq!(lk(&JOBS)[&a.id].look_misses, 2);
        // after the back-off's last step: one last read, still only through a free helper; even
        // when it gets a list (the helper answers, no window yet) no look follows it
        if let Some(j) = lk(&JOBS).get_mut(&a.id) {
            j.look_misses = LOOK_BACKOFF_MAX;
            j.looked_at = None;
        }
        lk(&reads).clear();
        let empty = |env: &str, limit: WindowsLimit| {
            if env == a.id {
                lk(&reads).push((env.to_string(), limit));
            }
            Some(json!([]))
        };
        rt.crash_watch_scan(&empty, &|| false, false);
        assert_eq!(*lk(&reads), vec![(a.id.clone(), LAST_LOOK)]);
        assert!(LAST_LOOK.idle_only && LAST_LOOK.wait == LAST_LOOK_READ);
        assert_eq!(lk(&JOBS)[&a.id].look_until, None);
        if let Some(j) = lk(&JOBS).get_mut(&a.id) {
            j.looked_at = None;
        }
        rt.crash_watch_scan(&empty, &|| false, false);
        std::thread::sleep(LOOK_EVERY);
        rt.crash_watch_scan(&none, &|| false, false);
        assert_eq!(lk(&reads).len(), 1, "no more looks");
        a.unlive(&rt);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_fault_line_that_comes_during_a_look_is_read_within_5_s() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-bound");
        let mut a = bed("bound-a", ended(json!(0), None));
        a.live(&rt, RunState::Running);
        a.job.ready_at_ms = None;
        rt.crash_watch_register(&a.id, a.job.clone());
        // a short look and the last one; the fault line comes from another environment
        for (misses, name) in [(0, "bound-b0"), (LOOK_BACKOFF_MAX, "bound-b5")] {
            let b = bed(name, ended(json!(0), None));
            rt.crash_watch_register(&b.id, b.job.clone());
            if let Some(j) = lk(&JOBS).get_mut(&a.id) {
                j.look_misses = misses;
                j.looked_at = None;
            }
            let offered = Mutex::new(None);
            let read = Mutex::new(None);
            // a look read takes as long as its limit allows: its wait, and a helper's start
            // when it may start one (capped, so a failure ends in seconds)
            let helper = |env: &str, limit: WindowsLimit| {
                if env == a.id {
                    assert!(b.job.tap.offer(LINE));
                    *lk(&offered) = Some(Instant::now());
                    let start = if limit.idle_only {
                        Duration::ZERO
                    } else {
                        HELPER_TIMEOUT
                    };
                    std::thread::sleep((limit.wait + start).min(Duration::from_secs(6)));
                    return None;
                }
                if env == b.id {
                    lk(&read).get_or_insert_with(Instant::now);
                }
                Some(json!([]))
            };
            rt.crash_watch_scan(&helper, &|| false, false);
            assert!(lk(&offered).is_some(), "{name}: a look was made");
            assert!(lk(&read).is_none(), "{name}");
            // the watcher's next pass, at once (the line wakes it)
            rt.crash_watch_scan(&helper, &|| false, false);
            let waited = lk(&read).expect("the fault was read") - lk(&offered).unwrap();
            assert!(waited <= Duration::from_secs(5), "{name}: {waited:?}");
            assert_eq!(cn::load(&b.job.record)["faults"][0]["verdict"], "silent");
        }
        a.unlive(&rt);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_launch_is_forgotten_only_once_its_log_is_gone() {
        let _one = one_at_a_time();
        let (rt, _, _, root) = crate::runtime::tests::test_runtime("cw-forget");
        let b = bed("forget", ended(json!(0), None));
        rt.crash_watch_register(&b.id, b.job.clone());
        let none = |_: &str, _: WindowsLimit| Some(json!([]));
        rt.crash_watch_scan(&none, &|| false, true);
        assert!(
            lk(&JOBS).contains_key(&b.id),
            "its pump may still hold lines"
        );
        b.job.tap.close();
        rt.crash_watch_scan(&none, &|| false, true);
        assert!(!lk(&JOBS).contains_key(&b.id));
        let _ = std::fs::remove_dir_all(root);
    }
}
