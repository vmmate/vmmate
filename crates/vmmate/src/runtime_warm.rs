//! Warm sessions in the runtime (docs/designs/controller-warm-session.md, rev 3 to 3.2).
//!
//! An eligible `run` that comes within `VMMATE_WARM_SESSION_S` of the previous run's end on
//! the same environment starts a session: an environment host, the engine's server started by
//! that host with a persistence delay, and a boot (a trivial program) before the run's own
//! program. Later runs in the window join it through the host (same sandbox instance) and skip
//! the server start and wineboot. A session ends at the first doubt: a different session key,
//! the idle window passed, a registry change while idle or in a watched class during a run
//! (vmmate-server's change counter), a leftover process, a timeout, memory pressure, a
//! helper, any stop of the environment. Ending is always `wineserver_kill` (flush, kill,
//! quiesce): nothing is killed selectively.

use super::*;
use crate::warm::{self, Counters};

/// One kept session.
pub(super) struct WarmRec {
    pub session: String,
    key: String,
    /// The environment directory (real path).
    dir: PathBuf,
    host: Arc<EnvHost>,
    server_pid: i32,
    server_start: Option<(u64, u64)>,
    started_ns: u64,
    idle_since_ns: u64,
    /// `W_CHG_GEN` at the last run's end: any change while idle ends the session.
    changes: u64,
    /// `W_CHG_WATCH_GEN` after the boot: a watched change during a run ends the session.
    watch_gen: u64,
    /// `W_CHG_WATCH_MASK` after the boot: a watched end names the classes new since.
    boot_mask: u64,
    boot_files: Vec<Option<(u64, u64, i64, i64)>>,
    runs: u32,
    pub log: PathBuf,
    /// The session log's pump (capped, masked; logcap.rs).
    pub log_pump: Arc<crate::logcap::Pump<crate::logcap::CappedLog>>,
    /// A helper ran while a run was in flight: end at that run's end.
    end_after_run: bool,
    /// A pre-boot's session (env_create, env_reset): the launch key a `launch` must present
    /// to adopt it (`warm::launch_key`), while no run has used it. None: a run started it.
    adopt_key: Option<String>,
}

#[derive(Default)]
pub(super) struct WarmState {
    recs: HashMap<String, WarmRec>,
    /// Per environment: when its last non-joined run's program exited (continuous clock).
    last_end: HashMap<String, u64>,
    /// Sessions being started (they count against the cap).
    pending: HashSet<String>,
    /// The engine's server has no change counter (an older vmmate-server, or the registry not
    /// in it): learned at the first session start, then no run tries again.
    no_counter: bool,
}

impl WarmState {
    pub fn has(&self, id: &str) -> bool {
        self.recs.contains_key(id)
    }
}

/// A cap slot reserved for a session start; released when dropped, so a run that fails
/// between the plan and the start never leaks it.
pub(super) struct Reservation<'a> {
    rt: &'a Runtime,
    id: String,
}

// Takes the warm lock: a `Plan` holding a reservation must never be dropped while that lock
// is held (it would deadlock).
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        lk(&self.rt.warm).pending.remove(&self.id);
    }
}

/// What a run does about warm sessions.
pub(super) enum Plan<'a> {
    Cold,
    Start {
        key: String,
        // boxed: the spawner is most of the plan (clippy large_enum_variant)
        host_spawner: Box<ConfinedSpawner>,
        copy: PathBuf,
        reserved: Reservation<'a>,
    },
    Join(Ticket),
}

/// A run's way into its session.
pub(super) struct Ticket {
    pub session: String,
    pub host: Arc<EnvHost>,
    pub log_pump: Arc<crate::logcap::Pump<crate::logcap::CappedLog>>,
    pub run_index: u32,
    /// A session's start: where its time went (host, server, boot, checks; ms).
    pub start_ms: Option<[f64; 4]>,
}

/// The `session` field of a run result.
pub(super) struct SessionNote {
    pub mode: &'static str,
    pub id: String,
    pub run_index: u32,
    pub ended: Option<String>,
    /// Why an eligible run did not start a session (`first`: not the second run of a burst,
    /// `pressure`, `cap`).
    pub cold: Option<&'static str>,
}

impl SessionNote {
    pub fn cold() -> Self {
        Self {
            mode: "cold",
            id: String::new(),
            run_index: 0,
            ended: None,
            cold: None,
        }
    }

    pub fn json(&self) -> Value {
        let mut v = json!({"mode": self.mode});
        if !self.id.is_empty() {
            v["id"] = json!(self.id);
            v["run_index"] = json!(self.run_index);
        }
        if let Some(e) = &self.ended {
            v["ended"] = json!(e);
        }
        if let Some(c) = self.cold {
            v["cold"] = json!(c);
        }
        v
    }
}

/// The session log's position now: bytes written so far, left-out ones included, so a
/// compaction of the log does not move it (logcap.rs). Drained first.
pub(super) fn log_len(pump: &crate::logcap::Pump<crate::logcap::CappedLog>) -> u64 {
    pump.drain(Duration::from_millis(500));
    pump.with_sink(|s| s.written())
}

/// What was written to the session log since `from` (at most 1 MiB, lossy UTF-8).
pub(super) fn log_slice(pump: &crate::logcap::Pump<crate::logcap::CappedLog>, from: u64) -> String {
    pump.drain(Duration::from_millis(500));
    String::from_utf8_lossy(&pump.with_sink(|s| s.slice_from(from, 1 << 20))).into_owned()
}

const NS: u64 = 1_000_000_000;

/// Whether a kept session may be adopted by a launch presenting `key` (launch-adopt): a
/// pre-boot's (`adopt_key`), of the launch's own environment directory, unused by any run.
fn adopt_verdict(
    same_dir: bool,
    adopt_key: Option<&str>,
    runs: u32,
    key: &str,
) -> std::result::Result<(), &'static str> {
    if !same_dir {
        return Err("dir");
    }
    let Some(k) = adopt_key else {
        return Err("not_preboot");
    };
    if runs != 0 {
        return Err("used");
    }
    if k != key {
        return Err("key");
    }
    Ok(())
}

/// A pre-booted session a launch adopted (`warm_adopt`).
pub(super) struct Adopted {
    pub session: String,
    pub host: Arc<EnvHost>,
    /// The device and mapped-grant caps its key's profile was rendered from.
    pub caps: (crate::grants::Capture, String),
    pub log: AdoptedLog,
}

/// The adopted session's log: its server's and services' stderr (the boot included), pumped
/// as long as the launch lives (a stopped pump would leave their writes to a closed pipe).
/// `fold_into` appends it to the launch's engine log; the file goes when this is dropped.
pub(super) struct AdoptedLog {
    pump: Arc<crate::logcap::Pump<crate::logcap::CappedLog>>,
    path: PathBuf,
}

impl AdoptedLog {
    /// The session's lines so far (from its boot; at most 1 MiB, masked and capped as written)
    /// into the launch's engine log, where a cold launch's server and services write theirs.
    pub fn fold_into(&self, run_log: &crate::logcap::Pump<crate::logcap::CappedLog>) {
        let text = log_slice(&self.pump, 0);
        if !text.is_empty() {
            run_log.drain(Duration::from_millis(500));
            run_log.with_sink(|s| s.append(text.as_bytes()));
        }
    }
}

impl Drop for AdoptedLog {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Ends an adopted session whose launch failed before the app became the environment's live
/// launch (an error between the adoption and the spawn, or a failed spawn): nothing else
/// would stop its server and services. A doomed environment is left to its destroy.
pub(super) struct AdoptGuard<'a> {
    rt: &'a Runtime,
    id: String,
    dir: PathBuf,
    armed: bool,
}

impl<'a> AdoptGuard<'a> {
    pub fn new(rt: &'a Runtime, id: &str, dir: &Path, armed: bool) -> Self {
        Self {
            rt,
            id: id.to_string(),
            dir: dir.to_path_buf(),
            armed,
        }
    }

    /// The launch owns the session now (live), or it was stopped already.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AdoptGuard<'_> {
    fn drop(&mut self) {
        if self.armed && !self.rt.is_doomed(&self.id) {
            let _ = self.rt.wineserver_kill(&self.dir);
            let _ = wait_quiesced(&self.dir, Duration::from_secs(10));
        }
    }
}

impl Runtime {
    /// Run `f` with the environment held still for a host-side write of its files: the
    /// cross-process lock taken and the run lock held (no launch, run or preboot of this
    /// controller starts meanwhile, no other controller at all); `f`'s argument says whether
    /// anything of it runs (a live app, a warm session being started, a server), when `f` must
    /// not write. With `end_idle` (the write changes something) an idle warm session is ended
    /// first, so `f` writes now: its callers write what
    /// the next launch needs before it starts (a launcher's AppDefaults, profile::launcher_children
    /// and clear_appdefaults), and a write deferred to the session's end was lost, since that
    /// launch takes the cold path (a launcher never matches a pre-boot's key) and nothing applied
    /// it (the first Steam launch in a new environment, whose env_create
    /// pre-boots). Under the run lock no run uses the session, so one without a live app is idle.
    pub(crate) fn with_env_still<T>(
        &self,
        id: &str,
        end_idle: bool,
        f: impl FnOnce(bool) -> T,
    ) -> Result<T> {
        let meta = self.meta(id)?;
        self.lock_env(id)?;
        let run_lock = self.run_lock(id);
        let _g = lk(&run_lock);
        if end_idle && !lk(&self.live).contains_key(id) && lk(&self.warm).recs.contains_key(id) {
            self.warm_end_id(id, "appdefaults");
        }
        let busy =
            lk(&self.live).contains_key(id) || self.warm_holds(id) || prefix_is_running(&meta.dir);
        Ok(f(busy))
    }

    /// Whether anything of the environment runs (a live app, a warm session, its server).
    pub(crate) fn env_busy(&self, id: &str) -> bool {
        lk(&self.live).contains_key(id)
            || self.warm_holds(id)
            || self.meta(id).is_ok_and(|m| prefix_is_running(&m.dir))
    }

    pub(super) fn run_lock(&self, id: &str) -> Arc<Mutex<()>> {
        lk(&self.run_locks)
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    /// Decide a run's session (the caller holds the run lock; `cmd` is the program's command).
    /// `evict`: may end the least recently used idle session of another environment at the cap
    /// (runs may; a pre-boot may not).
    #[allow(
        clippy::too_many_arguments,
        reason = "the parameters are independent inputs of one operation; a struct would only rename them"
    )]
    pub(super) fn warm_plan(
        &self,
        id: &str,
        meta: &EnvMeta,
        opts: &RunOptions,
        exe: &str,
        cmd: &EngineCmd,
        note: &mut SessionNote,
        evict: bool,
    ) -> Result<Plan<'_>> {
        let dir = &meta.dir;
        let window = warm::window_s();
        let eligible = warm_by_options(opts)
            && window > 0
            && opts.display == Display::Headless
            && opts.d3d11.installed_in(dir) == D3d11::Wine
            && opts.d3d9.installed_in(dir) == D3d9::Wine
            && opts.d3d8.layer_installed_in(dir, "d3d8") == D3d9::Wine
            && opts.ddraw.layer_installed_in(dir, "ddraw") == D3d9::Wine
            && opts.d3d12 == D3d12::None
            && route_allows_warm(super::routes_d2d(cmd), warm::d2d_route_warm())
            && !warm::is_installer(exe)
            && self.engine.server_cmd(dir, 1).is_some()
            && crate::envhost::host_exe().is_some();
        // the session key, only when it can matter
        // (a failure here makes the run cold, never fails it)
        let keyed = match (eligible, crate::envhost::host_exe()) {
            (true, Some(exe)) => crate::envhost::install_copy(&self.home, exe)
                .and_then(|copy| Ok((self.host_spawner(dir, &copy)?, copy)))
                .ok()
                .map(|(hs, copy)| {
                    let key = warm::session_key(hs.profile(), &host_cmd(&hs, cmd).env);
                    (key, hs, copy)
                }),
            _ => None,
        };
        if lk(&self.warm).recs.contains_key(id) {
            let check = match &keyed {
                None => Err("ineligible"),
                Some(_) if opts.fresh_session => Err("fresh"),
                Some((key, ..)) => self.warm_check(id, dir, key, window),
            };
            match check {
                Ok(t) => return Ok(Plan::Join(t)),
                Err(reason) => {
                    self.warm_end_id(id, reason);
                    note.ended = Some(reason.to_string());
                }
            }
        }
        // A server running here now is not ours (a dead controller's session, a helper's
        // boot): a run must never join it from another sandbox instance.
        if prefix_is_running(dir) {
            self.wineserver_kill(dir)?;
            let _ = wait_quiesced(dir, Duration::from_secs(10));
        }
        let _ = std::fs::remove_file(warm::marker_path(&self.envs_root(), id));
        let Some((key, host_spawner, copy)) = keyed else {
            return Ok(Plan::Cold);
        };
        if opts.fresh_session {
            return Ok(Plan::Cold);
        }
        if lk(&self.warm).no_counter {
            note.cold = Some("no_counter");
            return Ok(Plan::Cold);
        }
        if warm::memory_pressure_high() {
            note.cold = Some("pressure");
            return Ok(Plan::Cold);
        }
        // the first run already (default), or the second run of a burst only
        // (VMMATE_WARM_FIRST=0: a one-off command never leaves a session behind)
        let recent = warm::first_run_starts()
            || lk(&self.warm)
                .last_end
                .get(id)
                .is_some_and(|&t| warm::now_ns().saturating_sub(t) < window * NS);
        if !recent {
            note.cold = Some("first");
            return Ok(Plan::Cold);
        }
        if !self.warm_reserve(id, evict) {
            note.cold = Some("cap");
            return Ok(Plan::Cold);
        }
        Ok(Plan::Start {
            key,
            host_spawner: Box::new(host_spawner),
            copy,
            reserved: Reservation {
                rt: self,
                id: id.to_string(),
            },
        })
    }

    /// Start the warm session of a fresh environment (`env_create`, `env_reset`) before its
    /// first run, so that run joins it instead of paying the server start and the boot (MCP and
    /// the resident controller call it behind an ordered gate ticket taken before the reply, so
    /// the environment's next call waits for it). The session is the one a default `run`
    /// (headless, no trace, no locale, Wine's Direct3D) would start: the command comes from
    /// `run_command` with those options, and the prep is a starting run's (hygiene, host name,
    /// grants, serial registry, fonts, fresh frames). The launch that may adopt it is keyed
    /// apart, as a launch that names no option (`unnamed_launch_options`: vmmate's Direct3D by
    /// default). A run with other options gets another
    /// key and ends it, as it would end any session. Never takes a session slot from another
    /// environment (no eviction under the cap). `VMMATE_PREBOOT=0` turns it off.
    pub fn preboot(&self, id: &str) -> Value {
        match self.preboot_inner(id) {
            Ok(v) => v,
            Err(e) => json!({"started": false, "error": e.to_string()}),
        }
    }

    fn preboot_inner(&self, id: &str) -> Result<Value> {
        let skip = |why: &str| Ok(json!({"started": false, "skipped": why}));
        if !warm::preboot_on() || warm::window_s() == 0 {
            return skip("off");
        }
        if !self.agent_use_allowed(id) {
            return skip("needs_grant");
        }
        let t0 = std::time::Instant::now();
        // the host font fingerprint once for this pre-boot
        let _fonts = crate::hostfonts::launch_scope();
        let mut ph = crate::util::Phases::new();
        let opts = self.display_for_engine(&RunOptions {
            display: Display::parse(None)?,
            d3d11: D3d11::parse(None)?,
            d3d9: D3d9::parse(None)?,
            d3d8: D3d9::parse(None)?,
            ddraw: D3d9::parse(None)?,
            warm: true,
            ..RunOptions::default()
        });
        let meta = self.meta(id)?;
        self.check_live(id)?;
        self.lock_env(id)?;
        self.ensure_space()?;
        let run_lock = self.run_lock(id);
        let _run_guard = lk(&run_lock);
        if lk(&self.live).contains_key(id) || self.warm_holds(id) || prefix_is_running(&meta.dir) {
            return skip("busy");
        }
        {
            let st = lk(&self.warm);
            if st.recs.len() + st.pending.len() >= warm::CAP {
                return skip("cap");
            }
        }
        ph.mark("locks");
        let exe = "C:\\windows\\system32\\cmd.exe";
        self.update_recover(id, &meta)?;
        // R3: a pre-boot is often the first start after an engine update: it takes the engine's
        // snapshot as a launch does (VMMATE_AUTO_SNAPSHOT's engine trigger only; nothing runs
        // here yet), and its command records the engine only once that rollback point exists
        let on = AutoTriggers::from_env();
        let auto_snapshot = super::env_snap::auto_report(self.auto_snapshot_at_start(
            id,
            &meta,
            exe,
            &[],
            super::env_snap::StartSite::Run { joined: false },
            AutoTriggers {
                engine: on.engine,
                ..AutoTriggers::default()
            },
        ));
        let skip = |why: &str| {
            let mut v = json!({"started": false, "skipped": why});
            if let Some(a) = &auto_snapshot {
                v["auto_snapshot"] = a.clone();
            }
            Ok(v)
        };
        // Edge's renderer AppContainer policy (edgeac.rs) while nothing runs here: the launch
        // that adopts this session finds it in line (a launch that has to write it starts cold).
        // Link-safe like every registry write here, so it need not wait for the hygiene below; a
        // failed write is logged and leaves the launch's cold start as the fallback
        crate::edgeac::ensure_policy(
            crate::edgeac::switch_on(std::env::var_os(crate::edgeac::SWITCH).as_deref()),
            &meta.dir,
        );
        // the claim holds the d3d12.dll in place until the session has started
        let (cmd, display, _d3d12, ..) =
            self.run_command(id, &meta, exe, &[], &opts, None, None)?;
        let mut note = SessionNote::cold();
        let Plan::Start {
            key,
            host_spawner,
            copy,
            reserved,
        } = self.warm_plan(id, &meta, &opts, exe, &cmd, &mut note, false)?
        else {
            return skip(note.cold.unwrap_or("ineligible"));
        };
        // What a default launch must present to adopt this session (launch-adopt): the key of
        // the command a launch that names no option gets, built as `launch` builds it, not of
        // this session's own command. They differ in the Direct3D overrides (unnamed: vmmate's
        // for a launch, Wine's for this session, which also serves warm headless runs); those
        // act only in a process that loads the API, which no session process does, and the
        // adopted app gets its own through its own command. A launch with other choices
        // (named, a title profile's Direct3D or upscaling, steam.exe) presents another key and runs
        // cold (e2e launch-adopt).
        let lopts = self.unnamed_launch_options(&meta.dir)?;
        let ld3d12 = self.d3d12_when_free(&meta.dir, lopts.d3d12);
        let (lcmd, ..) = self.command_for(id, &meta, exe, &[], &lopts, None, ld3d12)?;
        let adopt_key = Some(self.launch_key_of(&host_spawner, &lcmd, &meta));
        ph.mark("plan");
        // what a run starting a session does first, while nothing runs (run_to_completion)
        let serial = self.hygiene(&meta)?;
        if !prefix_is_running(&meta.dir) {
            self.scrub_host(&meta.dir, &meta.host_name())?;
        }
        self.start_grant_session(&meta)?;
        if !prefix_is_running(&meta.dir) {
            self.refresh_registry_edits(id, &meta);
        }
        self.serial_registry(&meta, serial)?;
        self.refresh_host_fonts(&meta, !prefix_is_running(&meta.dir));
        self.refresh_icu(&meta, !prefix_is_running(&meta.dir));
        self.frames_dir(&meta, display)?;
        let _ = self.perf_dir(&meta.dir, true);
        // an env_destroy that arrived meanwhile (it dooms at arrival, then waits for this
        // pre-boot's gate): no session starts, so the destroy's turn comes now
        self.check_live(id)?;
        ph.mark("prep");
        let mut out = match self.warm_start(
            id,
            &meta,
            key,
            &host_spawner,
            &copy,
            &cmd,
            reserved,
            adopt_key,
        ) {
            Ok(t) => json!({
                "started": true,
                "session": t.session,
                "timings_ms": ph.json(),
                "start_ms": t.start_ms,
                "ms": t0.elapsed().as_secs_f64() * 1000.0,
            }),
            Err(reason) => json!({"started": false, "ended": reason}),
        };
        if let Some(a) = auto_snapshot {
            out["auto_snapshot"] = a;
        }
        Ok(out)
    }

    /// The launch key (`warm::launch_key`) of the engine command `cmd` started through `hs` in
    /// the environment `meta`: the one computation for the key a pre-boot offers
    /// (`preboot_inner`) and the key a launch presents (`warm_adopt`).
    pub(super) fn launch_key_of(
        &self,
        hs: &ConfinedSpawner,
        cmd: &EngineCmd,
        meta: &EnvMeta,
    ) -> String {
        let egress = self
            .effective_egress_mode(meta)
            .map(crate::egress::Mode::name);
        warm::launch_key(hs.profile(), &host_cmd(hs, cmd).env, &meta.services, egress)
    }

    /// The options `launch` runs with when its caller names none (the MCP tool's defaults,
    /// `RunOptions::with_unnamed_d3d` for an unknown program, then `launch`'s own
    /// `presented_launch` and `display_for_engine`): what a pre-boot keys its adopting launch
    /// with. A program whose title profile chooses its Direct3D or upscaling, or steam.exe,
    /// gets other choices, hence another key, and runs cold.
    pub(super) fn unnamed_launch_options(&self, dir: &Path) -> Result<RunOptions> {
        let o = RunOptions {
            display: Display::parse(None)?,
            ..RunOptions::default()
        }
        .with_unnamed_d3d(D3dDefault::from_env(), None, false);
        Ok(self.display_for_engine(&self.presented_launch(&o, dir)))
    }

    /// A `launch` adopts the pre-booted session of `meta` (launch-adopt; design:
    /// controller-warm-session.md, increment 4) instead of ending it and booting again.
    /// `cmd` is the launch's command as the app will get it, minus nothing: the launch key
    /// leaves out only the app-only variables (`warm::app_only_var`). Taken under the
    /// environment's run lock, before any of the launch's preparation:
    /// - the session is a pre-boot's that no run has used (`adopt_key`, `runs == 0`), of this
    ///   environment's directory;
    /// - the launch key equals the pre-boot's (profile, environment, services, egress);
    /// - every check a run's join makes (`warm_check`: age, idle window, host alive, the
    ///   server's identity from its lock, no registry change while idle, no linked watched
    ///   path, no leftover process).
    ///
    /// On success the record leaves the warm map (the session is the launch's from here: no
    /// expiry, eviction or helper can end it as a warm session) and its marker goes, as a cold
    /// launch has none. On Err the caller ends the session (if any) and takes today's path;
    /// "none" and "off" mean there was nothing to adopt. `frames_ok`: the environment's frames
    /// directory, if its display has one, is still the real directory the pre-boot made.
    pub(super) fn warm_adopt(
        &self,
        id: &str,
        meta: &EnvMeta,
        cmd: &EngineCmd,
        frames_ok: bool,
    ) -> std::result::Result<Adopted, &'static str> {
        if !warm::adopt_on() {
            return Err("off");
        }
        let window = warm::window_s();
        if window == 0 {
            return Err("off");
        }
        if !lk(&self.warm).recs.contains_key(id) {
            return Err("none");
        }
        // the frames directory the pre-boot made, still a real directory (it is kept)
        if !frames_ok {
            return Err("frames");
        }
        let run_lock = self.run_lock(id);
        let _run_guard = lk(&run_lock);
        let exe = crate::envhost::host_exe().ok_or("host")?;
        let copy = crate::envhost::install_copy(&self.home, exe).map_err(|_| "host")?;
        // the caps the profile below is rendered from (recorded with the host on adoption)
        let caps = (
            self.capture_of(&meta.dir),
            crate::mapped::fingerprint(&self.grants_of(&meta.dir)),
        );
        let hs = self.host_spawner(&meta.dir, &copy).map_err(|_| "host")?;
        let key = self.launch_key_of(&hs, cmd, meta);
        let real = crate::policy::real_path(&meta.dir);
        let run_key = {
            let st = lk(&self.warm);
            let r = st.recs.get(id).ok_or("gone")?;
            adopt_verdict(r.dir == real, r.adopt_key.as_deref(), r.runs, &key)?;
            r.key.clone()
        };
        let t = self.warm_check(id, &meta.dir, &run_key, window)?;
        let rec = {
            let mut st = lk(&self.warm);
            match st.recs.get(id) {
                // (a helper that arrived since the check marks the session to end: not adopted)
                Some(r) if r.session == t.session && !r.end_after_run => st.recs.remove(id),
                _ => None,
            }
        }
        .ok_or("gone")?;
        let _ = std::fs::remove_file(warm::marker_path(&self.envs_root(), id));
        Ok(Adopted {
            session: rec.session,
            host: rec.host,
            caps,
            log: AdoptedLog {
                pump: rec.log_pump,
                path: rec.log,
            },
        })
    }

    /// Reserve a session slot for `id` under the cap, ending the least recently used idle
    /// session when one can be taken without waiting.
    fn warm_reserve(&self, id: &str, evict: bool) -> bool {
        for _ in 0..=warm::CAP {
            let victim = {
                let mut st = lk(&self.warm);
                if st.recs.len() + st.pending.len() < warm::CAP {
                    st.pending.insert(id.to_string());
                    return true;
                }
                // a pre-boot never ends another environment's session to make room
                if !evict {
                    return false;
                }
                st.recs
                    .iter()
                    .filter(|(k, _)| k.as_str() != id)
                    .min_by_key(|(_, r)| r.idle_since_ns)
                    .map(|(k, _)| k.clone())
            };
            let Some(v) = victim else {
                return false;
            };
            let l = self.run_lock(&v);
            let guard = match l.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return false,
            };
            self.warm_end_id(&v, "cap");
            drop(guard);
        }
        false
    }

    /// Whether the kept session of `id` may take this run.
    fn warm_check(
        &self,
        id: &str,
        dir: &Path,
        key: &str,
        window: u64,
    ) -> std::result::Result<Ticket, &'static str> {
        let now = warm::now_ns();
        let (t, server_pid, server_start, changes) = {
            let st = lk(&self.warm);
            let r = st.recs.get(id).ok_or("gone")?;
            if r.key != key {
                return Err("key");
            }
            if r.end_after_run {
                return Err("helper");
            }
            if now.saturating_sub(r.started_ns) >= warm::MAX_AGE_S * NS {
                return Err("age");
            }
            if now.saturating_sub(r.idle_since_ns) >= window * NS {
                return Err("expired");
            }
            if !r.host.alive() {
                return Err("host");
            }
            (
                Ticket {
                    session: r.session.clone(),
                    host: r.host.clone(),
                    log_pump: r.log_pump.clone(),
                    run_index: r.runs,
                    start_ms: None,
                },
                r.server_pid,
                r.server_start,
                r.changes,
            )
        };
        // The server is the session's (pid and start time from its lock, not from the guest-
        // writable mirror), running from its directory with the engine's image.
        let sd = crate::policy::real_path(&wine_server_dir(dir).map_err(|_| "server")?);
        let root = crate::policy::real_path(self.engine.install_root());
        if crate::run::server_lock_owner(&sd) != Some(server_pid)
            || process_start(server_pid) != server_start
            || crate::run::process_cwd(server_pid).as_deref() != Some(sd.as_path())
            || !crate::run::process_exe(server_pid).is_some_and(|e| e.starts_with(&root))
        {
            return Err("server");
        }
        let c = warm::read_counters(&sd).ok_or("no_counter")?;
        if c.changes != changes {
            return Err("idle_change");
        }
        if c.watch_mask & warm::CHG_LINKED != 0 {
            return Err("linked");
        }
        if self.warm_leftovers(dir, Some(server_pid), Some(t.host.pid())) {
            return Err("drift");
        }
        Ok(t)
    }

    /// Start a session for `id`: host, server, boot. On any failure everything started is
    /// ended (`wineserver_kill`) and the run goes cold.
    #[allow(
        clippy::too_many_arguments,
        reason = "the parameters are independent inputs of one operation; a struct would only rename them"
    )]
    pub(super) fn warm_start(
        &self,
        id: &str,
        meta: &EnvMeta,
        key: String,
        host_spawner: &ConfinedSpawner,
        copy: &Path,
        cmd: &EngineCmd,
        reserved: Reservation<'_>,
        adopt_key: Option<String>,
    ) -> std::result::Result<Ticket, &'static str> {
        let dir = &meta.dir;
        let session = new_id();
        let log = self.runs_root().join(format!("session-{id}-{session}.log"));
        let started = warm::now_ns();
        let r = self.warm_boot(
            id,
            dir,
            &session,
            &log,
            key,
            host_spawner,
            copy,
            cmd,
            started,
            adopt_key,
        );
        drop(reserved);
        if matches!(r, Err("no_counter")) {
            lk(&self.warm).no_counter = true;
        }
        if r.is_err() {
            let _ = self.wineserver_kill(dir);
            let _ = wait_quiesced(dir, Duration::from_secs(10));
            let _ = std::fs::remove_file(warm::marker_path(&self.envs_root(), id));
            let _ = std::fs::remove_file(&log);
        }
        r
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the parameters are independent inputs of one operation; a struct would only rename them"
    )]
    fn warm_boot(
        &self,
        id: &str,
        dir: &Path,
        session: &str,
        log: &Path,
        key: String,
        host_spawner: &ConfinedSpawner,
        copy: &Path,
        cmd: &EngineCmd,
        started: u64,
        adopt_key: Option<String>,
    ) -> std::result::Result<Ticket, &'static str> {
        let window = warm::window_s();
        let t0 = std::time::Instant::now();
        // A doomed environment (an env_destroy arrived) starts nothing more: checked before each
        // spawn, so a destroy waiting behind a pre-boot does not wait for a whole boot. (Its own
        // kill after its turn still covers a process started just before the doom.)
        let live = || {
            if self.is_doomed(id) {
                Err("gone")
            } else {
                Ok(())
            }
        };
        live()?;
        let host = Arc::new(
            EnvHost::start(host_spawner, copy, crate::policy::real_path(dir))
                .map_err(|_| "host")?,
        );
        let t_host = t0.elapsed();
        // registered with the environment's hosts: every `wineserver_kill` ends it too
        if let Some(old) = lk(&self.hosts).insert(id.to_string(), host.clone()) {
            old.kill();
        }
        // The marker first (no server yet): from now on another controller's reads that would
        // start a helper here are refused (rev 3.1, 5); updated with the server after the boot.
        let me = std::process::id() as i32;
        let mut marker = warm::Marker {
            session: session.to_string(),
            controller_pid: me,
            controller_start: process_start(me),
            server_pid: None,
            server_start: None,
        };
        let mpath = warm::marker_path(&self.envs_root(), id);
        warm::write_marker(&mpath, &marker).map_err(|_| "io")?;
        let null = || File::open("/dev/null").map_err(|_| "io");
        // the session's processes write through the same capped, masked pump as a run's
        let (logf, log_pump) = super::engine_log_pipe(log).map_err(|_| "io")?;
        let log_pump = Arc::new(log_pump);
        // the server, persisting past the controller's window (the backstop for a lost
        // controller); its parent exits once the socket accepts
        let server = self
            .engine
            .server_cmd(dir, window + warm::SERVER_MARGIN_S)
            .ok_or("no_server_cmd")?;
        live()?;
        let (n0, n1) = (null()?, null()?);
        let srv = host
            .spawn(
                &host_cmd(host_spawner, &server),
                [n0.as_raw_fd(), n1.as_raw_fd(), logf.as_raw_fd()],
            )
            .map_err(|_| "server")?;
        match srv.wait_timeout(Duration::from_secs(5)) {
            Some(st) if st.success() => {}
            _ => return Err("server"),
        }
        let t_server = t0.elapsed();
        // the boot: wineboot --init and the services, before the run's program, with the
        // program's environment (the session's processes keep it)
        let mut boot = cmd.clone();
        boot.args = ["C:\\windows\\system32\\cmd.exe", "/c", "exit"]
            .iter()
            .map(OsString::from)
            .collect();
        live()?;
        let (n0, n1) = (null()?, null()?);
        let b = host
            .spawn(
                &host_cmd(host_spawner, &boot),
                [n0.as_raw_fd(), n1.as_raw_fd(), logf.as_raw_fd()],
            )
            .map_err(|_| "boot")?;
        match b.wait_timeout(Duration::from_secs(30)) {
            Some(st) if st.success() => {}
            _ => return Err("boot"),
        }
        let t_boot = t0.elapsed();
        let sd = crate::policy::real_path(&wine_server_dir(dir).map_err(|_| "server")?);
        let c: Counters = warm::read_counters(&sd).ok_or("no_counter")?;
        if c.watch_mask & warm::CHG_LINKED != 0 {
            return Err("linked");
        }
        // the lock's holder only if it is the environment's wineserver (a guest can hold it)
        let root = crate::policy::real_path(self.engine.install_root());
        let server_pid = crate::run::verified_server(&sd, &root).ok_or("server")?;
        let server_start = process_start(server_pid);
        if self.warm_leftovers(dir, Some(server_pid), Some(host.pid())) {
            return Err("drift");
        }
        marker.server_pid = Some(server_pid);
        marker.server_start = server_start;
        warm::write_marker(&mpath, &marker).map_err(|_| "io")?;
        // A destroy or reset may have stopped the environment meanwhile (it takes no run
        // lock): then no record is made.
        if self.is_doomed(id) || !host.alive() {
            return Err("gone");
        }
        let now = warm::now_ns();
        lk(&self.warm).recs.insert(
            id.to_string(),
            WarmRec {
                session: session.to_string(),
                key,
                dir: crate::policy::real_path(dir),
                host: host.clone(),
                server_pid,
                server_start,
                started_ns: started,
                idle_since_ns: now,
                changes: c.changes,
                watch_gen: c.watch_gen,
                boot_mask: c.watch_mask,
                boot_files: warm::boot_files(dir),
                runs: 0,
                log: log.to_path_buf(),
                log_pump: log_pump.clone(),
                end_after_run: false,
                adopt_key,
            },
        );
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        Ok(Ticket {
            session: session.to_string(),
            host,
            log_pump,
            run_index: 0,
            start_ms: Some([
                ms(t_host),
                ms(t_server - t_host),
                ms(t_boot - t_server),
                ms(t0.elapsed() - t_boot),
            ]),
        })
    }

    /// A cold run's end, before its environment is stopped: wait (up to `SETTLE_MS`) for the
    /// console hosts to exit by themselves, so the last output reaches the console. Other
    /// processes the run left are stopped with the environment right after: no wait for them.
    pub(super) fn settle_run_processes(&self, dir: &Path) {
        let _ = self.wait_gone(dir, |p| {
            crate::run::process_argv0(p).is_some_and(|a| {
                a.rsplit(['\\', '/'])
                    .next()
                    .is_some_and(|b| b.eq_ignore_ascii_case("conhost.exe"))
            })
        });
    }

    /// Engine processes of the environment other than Wine's system images, after a short
    /// settle for those still exiting (rev 3.1, 1): true when any is left.
    /// Processes of the environment other than its session's own (`keep`: the session's
    /// server, by pid, its native registry server, and the host, by pid) and Wine's system
    /// images, after a short settle (rev 3.1, 1). A process in the environment's sandbox that is
    /// no engine image (or that left the environment's directory) counts: something a run left
    /// (audit 2026-10-18, H1).
    fn warm_leftovers(&self, dir: &Path, server: Option<i32>, host: Option<i32>) -> bool {
        let root = crate::policy::real_path(self.engine.install_root());
        self.wait_gone(dir, |p| {
            if Some(p) == server || Some(p) == host {
                return false;
            }
            match crate::run::process_exe(p) {
                Some(e) if e.starts_with(&root) => {
                    !(server.is_some()
                        && crate::run::parent_pid(p) == server
                        && e.ends_with("bin/vmmate-server"))
                        && !crate::run::process_argv0(p).is_some_and(|a| warm::is_system_image(&a))
                        && !warm::is_spare_loader(p)
                }
                _ => true,
            }
        })
    }

    /// Whether engine processes of the environment matching `counts` are still there after
    /// up to `SETTLE_MS` for them to exit by themselves.
    fn wait_gone(&self, dir: &Path, counts: impl Fn(i32) -> bool) -> bool {
        self.wait_gone_until(
            dir,
            Instant::now() + Duration::from_millis(warm::SETTLE_MS),
            counts,
        )
    }

    /// A cold run with `wait_children` (`RunOptions::wait_children`), its program exited: wait
    /// up to `limit` for the engine processes it left in the environment (not Wine's system
    /// images, console hosts, spare loaders or the server) to end. True when some are still
    /// there at the limit.
    pub(super) fn wait_run_children(
        &self,
        dir: &Path,
        limit: Duration,
        installer_dirs: &[String],
    ) -> bool {
        let root = crate::policy::real_path(self.engine.install_root());
        self.wait_gone_until(
            dir,
            Instant::now() + limit,
            |p| match crate::run::process_exe(p) {
                Some(e) if e.starts_with(&root) => {
                    !e.ends_with("bin/vmmate-server")
                        && !e.ends_with("bin/wineserver")
                        && !crate::run::process_argv0(p).is_some_and(|a| {
                            warm::is_system_image(&a)
                                || a.rsplit(['\\', '/'])
                                    .next()
                                    .is_some_and(|b| b.eq_ignore_ascii_case("conhost.exe"))
                        })
                        && !warm::is_spare_loader(p)
                        && (installer_dirs.is_empty()
                            || crate::run::process_argv0(p)
                                .is_some_and(|a| super::is_install_process(&a, installer_dirs))
                            || super::under_msiexec(
                                p,
                                crate::run::process_argv0,
                                crate::run::parent_pid,
                            ))
                }
                _ => false,
            },
        )
    }

    /// `wait_gone` until `deadline` (polled every 20 ms for the first second, then every 250 ms).
    fn wait_gone_until(&self, dir: &Path, deadline: Instant, counts: impl Fn(i32) -> bool) -> bool {
        let real = crate::policy::real_path(dir);
        let t0 = Instant::now();
        loop {
            // Wine's processes by directory and image, and every process in the environment's
            // sandbox wherever it went (audit 2026-10-18, H1)
            let mut pids = crate::run::engine_pids_in(&real, |e| self.engine.owns_image(e));
            let sd = crate::env::ensure_server_dir(dir)
                .ok()
                .map(|sd| crate::policy::real_path(&sd));
            pids.extend(crate::run::sandboxed_pids_in(
                &real,
                &crate::policy::real_path(self.engine.install_root()),
                sd.as_deref(),
            ));
            pids.sort_unstable();
            pids.dedup();
            let left = pids
                .into_iter()
                .any(|p| counts(p) && crate::run::pid_exists(p));
            if !left {
                return false;
            }
            if Instant::now() >= deadline {
                return true;
            }
            let step = if t0.elapsed() < Duration::from_secs(1) {
                20
            } else {
                250
            };
            std::thread::sleep(Duration::from_millis(step));
        }
    }

    /// The end checks of a warm run (its program has exited). Returns why the session ended,
    /// or None when it is kept.
    pub(super) fn warm_after_run(
        &self,
        id: &str,
        dir: &Path,
        session: &str,
        timed_out: bool,
        exit_ns: u64,
    ) -> Option<&'static str> {
        let verdict = (|| -> std::result::Result<Counters, &'static str> {
            if timed_out {
                return Err("timeout");
            }
            let (watch_gen, boot_mask, files, host, server_pid) = {
                let st = lk(&self.warm);
                let r = st
                    .recs
                    .get(id)
                    .filter(|r| r.session == session)
                    .ok_or("gone")?;
                if r.end_after_run {
                    return Err("helper");
                }
                (
                    r.watch_gen,
                    r.boot_mask,
                    r.boot_files.clone(),
                    r.host.clone(),
                    r.server_pid,
                )
            };
            if !host.alive() {
                return Err("host");
            }
            if self.warm_leftovers(dir, Some(server_pid), Some(host.pid())) {
                return Err("drift");
            }
            let sd = crate::policy::real_path(&wine_server_dir(dir).map_err(|_| "server")?);
            let c = warm::read_counters(&sd).ok_or("no_counter")?;
            if c.watch_gen != watch_gen {
                // the classes first changed during this session (bits: RUN 1, PFRO 2, SERVICES 4)
                return Err(match c.watch_mask & !boot_mask & 7 {
                    1 => "watched_run",
                    2 => "watched_pfro",
                    4 => "watched_services",
                    _ => "watched",
                });
            }
            if c.watch_mask & warm::CHG_LINKED != 0 {
                return Err("linked");
            }
            if warm::boot_files(dir) != files {
                return Err("boot_files");
            }
            if warm::memory_pressure_high() {
                return Err("pressure");
            }
            if warm::window_s() == 0 {
                return Err("off");
            }
            Ok(c)
        })();
        let mut st = lk(&self.warm);
        st.last_end.insert(id.to_string(), exit_ns);
        match verdict {
            Ok(c) => {
                // only the session this run belongs to, never re-inserted (a doom wins)
                if let Some(r) = st.recs.get_mut(id).filter(|r| r.session == session) {
                    r.idle_since_ns = exit_ns;
                    r.changes = c.changes;
                    r.runs += 1;
                }
                None
            }
            Err(reason) => {
                drop(st);
                if reason != "gone" {
                    self.warm_end_id(id, reason);
                }
                Some(reason)
            }
        }
    }

    /// A cold run's end: the second-run rule counts from here.
    pub(super) fn warm_note_end(&self, id: &str, exit_ns: u64) {
        lk(&self.warm).last_end.insert(id.to_string(), exit_ns);
    }

    /// After a write into a warm environment that kept its session (a single-file `install`):
    /// a file the boot acts on (wininit.ini renames, the prefix update stamp) that changed
    /// ends the session, so the next run boots again and acts on it.
    pub(super) fn warm_end_if_boot_files_changed(&self, id: &str) {
        let changed = lk(&self.warm)
            .recs
            .get(id)
            .is_some_and(|r| warm::boot_files(&r.dir) != r.boot_files);
        if changed {
            self.warm_end_id(id, "boot_files");
        }
    }

    /// End `id`'s session, if it has one (flush, kill, quiesce).
    pub(super) fn warm_end_id(&self, id: &str, _reason: &str) {
        let rec = lk(&self.warm).recs.remove(id).map(|r| (r.dir, r.log));
        if let Some((dir, log)) = rec {
            let _ = self.wineserver_kill(&dir);
            let _ = wait_quiesced(&dir, Duration::from_secs(10));
            let _ = std::fs::remove_file(log);
        }
        let _ = std::fs::remove_file(warm::marker_path(&self.envs_root(), id));
    }

    /// The hosts of the warm sessions kept for `real` (a real path).
    pub(super) fn warm_hosts_of(&self, real: &Path) -> Vec<Arc<EnvHost>> {
        lk(&self.warm)
            .recs
            .values()
            .filter(|r| r.dir == real)
            .map(|r| r.host.clone())
            .collect()
    }

    /// The environment in `dir` is being stopped: drop its session record and marker (the
    /// caller kills its processes and hosts).
    pub(super) fn warm_forget_dir(&self, dir: &Path) {
        let real = crate::policy::real_path(dir);
        let ids: Vec<String> = {
            let mut st = lk(&self.warm);
            let ids: Vec<String> = st
                .recs
                .iter()
                .filter(|(_, r)| r.dir == real)
                .map(|(k, _)| k.clone())
                .collect();
            for i in &ids {
                if let Some(r) = st.recs.remove(i) {
                    let _ = std::fs::remove_file(&r.log);
                }
            }
            ids
        };
        for i in ids {
            let _ = std::fs::remove_file(warm::marker_path(&self.envs_root(), &i));
        }
    }

    /// A helper is about to start in `dir`: it would join the session's server from another
    /// sandbox instance. With no run in flight the session ends first; with one, the helper
    /// runs as next to any running program and the session ends at that run's end.
    pub(super) fn warm_before_helper(&self, dir: &Path) {
        let real = crate::policy::real_path(dir);
        let Some(id) = lk(&self.warm)
            .recs
            .iter()
            .find(|(_, r)| r.dir == real)
            .map(|(k, _)| k.clone())
        else {
            return;
        };
        let l = self.run_lock(&id);
        let guard = match l.try_lock() {
            Ok(g) => Some(g),
            Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        };
        match guard {
            Some(_g) => self.warm_end_id(&id, "helper"),
            None => {
                if let Some(r) = lk(&self.warm).recs.get_mut(&id) {
                    r.end_after_run = true;
                }
            }
        }
    }

    /// At open: sessions whose controller died (rev 3.2, N1). Each is ended only while this
    /// controller holds the environment's lock for a moment; a busy lock means another
    /// controller has the environment and its own cold-start kill handles any leftover.
    pub(super) fn warm_reap_markers(&self) {
        let Ok(rd) = std::fs::read_dir(self.envs_root()) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".warm") else {
                continue;
            };
            if Self::validate_id(id).is_err() {
                continue;
            }
            let path = e.path();
            let marker = crate::warm::read_marker(&path);
            if marker.as_ref().is_some_and(|m| m.controller_alive()) {
                continue;
            }
            let lock = self.envs_root().join(format!("{id}.lock"));
            let Ok(f) = acquire_lock(&lock) else {
                continue;
            };
            if let Ok(meta) = self.meta(id) {
                if prefix_is_running(&meta.dir) {
                    let _ = self.wineserver_kill(&meta.dir);
                } else {
                    let _ = self.sweep_sandboxed(&meta.dir, false); // what a gone session left (H1)
                }
            }
            let _ = std::fs::remove_file(&path);
            if let Some(m) = marker.filter(|m| Self::validate_id(&m.session).is_ok()) {
                let _ = std::fs::remove_file(
                    self.runs_root()
                        .join(format!("session-{id}-{}.log", m.session)),
                );
            }
            // not holding it: no pid of ours left in the lock file
            let _ = f.set_len(0);
            drop(f);
        }
    }

    /// This controller just took environment `id`'s lock: a session a dead controller kept
    /// here (its marker) ends now, before anything (a helper's read, a run) could join its
    /// server from another sandbox instance (audit 2026-10-18, H2).
    pub(super) fn warm_reap_one(&self, id: &str) {
        let path = warm::marker_path(&self.envs_root(), id);
        let Some(marker) = warm::read_marker(&path) else {
            return;
        };
        // a live controller's (ours included: our warm code owns its markers) is never reaped here
        if marker.controller_alive() {
            return;
        }
        if let Ok(meta) = self.meta(id) {
            if prefix_is_running(&meta.dir) {
                let _ = self.wineserver_kill(&meta.dir);
            } else {
                let _ = self.sweep_sandboxed(&meta.dir, false); // what a gone session left (H1)
            }
        }
        let _ = std::fs::remove_file(&path);
        if Self::validate_id(&marker.session).is_ok() {
            let _ = std::fs::remove_file(
                self.runs_root()
                    .join(format!("session-{id}-{}.log", marker.session)),
            );
        }
    }

    /// The controller exits: end every kept session.
    pub(super) fn warm_end_all(&self) {
        let ids: Vec<String> = lk(&self.warm).recs.keys().cloned().collect();
        for id in ids {
            self.warm_end_id(&id, "exit");
        }
    }

    /// End the sessions whose idle window (or maximum age) has passed. Runs check this lazily at
    /// their start; a resident controller also calls it between calls (none in flight), so an
    /// expired session does not keep it resident or keep its environment locked.
    pub fn warm_end_expired(&self) {
        let window = warm::window_s();
        let now = warm::now_ns();
        let ids: Vec<String> = lk(&self.warm)
            .recs
            .iter()
            .filter(|(_, r)| {
                now.saturating_sub(r.idle_since_ns) >= window * NS
                    || now.saturating_sub(r.started_ns) >= warm::MAX_AGE_S * NS
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.warm_end_id(&id, "expired");
        }
    }

    /// `warm_end_expired` for a caller that holds no lock and must not wait (the MCP server
    /// after its last call): each expired session is ended only with `pass(id)`, an exclusive
    /// place on the environment's gate taken without waiting (None: a call is queued or running
    /// there: it decides itself), and while its run lock is free. Calls that arrive meanwhile
    /// queue behind it, so nothing starts in the environment while the session is ended.
    pub fn warm_end_expired_idle(&self, pass: impl Fn(&str) -> Option<crate::gate::Pass>) {
        let window = warm::window_s();
        let now = warm::now_ns();
        let ids: Vec<String> = lk(&self.warm)
            .recs
            .iter()
            .filter(|(_, r)| {
                now.saturating_sub(r.idle_since_ns) >= window * NS
                    || now.saturating_sub(r.started_ns) >= warm::MAX_AGE_S * NS
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let Some(gate) = pass(&id) else { continue };
            let l = self.run_lock(&id);
            let guard = match l.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => continue,
            };
            // still expired under the run lock (a run may have joined and ended since)
            let expired = lk(&self.warm).recs.get(&id).is_some_and(|r| {
                let now = warm::now_ns();
                now.saturating_sub(r.idle_since_ns) >= window * NS
                    || now.saturating_sub(r.started_ns) >= warm::MAX_AGE_S * NS
            });
            if expired {
                self.warm_end_id(&id, "expired");
            }
            drop(guard);
            drop(gate);
        }
    }

    /// No warm session is held or being started.
    pub(super) fn warm_is_empty(&self) -> bool {
        let st = lk(&self.warm);
        st.recs.is_empty() && st.pending.is_empty()
    }

    /// A warm session of environment `id` is held or being started.
    pub(super) fn warm_holds(&self, id: &str) -> bool {
        let st = lk(&self.warm);
        st.recs.contains_key(id) || st.pending.contains(id)
    }

    /// `status` view of a kept session.
    pub(super) fn warm_status(&self, id: &str) -> Option<Value> {
        let st = lk(&self.warm);
        let r = st.recs.get(id)?;
        Some(json!({
            "session": r.session,
            "idle_s": (warm::now_ns().saturating_sub(r.idle_since_ns) / 1_000_000) as f64 / 1000.0,
            "runs": r.runs,
        }))
    }
}

/// What the run's options allow: a warm session unless turned off, and never with
/// `wait_children`, which waits for the environment to empty (only a cold run does; a kept
/// session is ended as "ineligible").
fn warm_by_options(opts: &RunOptions) -> bool {
    opts.warm && !opts.wait_children
}

/// Whether a run's d2d1 device route (`routed`) lets it be warm: always without one; with one
/// unless `VMMATE_WARM_D2D=0` (`on` false). Before the d2d default flip a routed run was never
/// warm, so a default-on route would have made every headless run cold (agent runtime,
/// offline recipe runs).
fn route_allows_warm(routed: bool, on: bool) -> bool {
    !routed || on
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_runtime;
    use super::*;

    /// e2e launch-adopt / server-log (`ended: "key"` since the d3d-default flip d5a92e69): the
    /// key a pre-boot offers is the key of a default launch, built through the same option and
    /// command functions as the MCP `launch` tool and `Runtime::launch` (vmmate's Direct3D
    /// overrides when it is the default), not the key of the session's own command (Wine's,
    /// for warm headless runs). A launch that names other choices presents another key.
    #[test]
    fn the_preboot_offers_the_default_launch_key() {
        let (mut rt, id, dir, root) = test_runtime("adopt-key");
        // the controller's x64 build (a launch refuses vmmate's Direct3D from another build:
        // sync_d3d_builds)
        let x64 = root.join("x86_64-pc-windows-gnu");
        std::fs::create_dir_all(&x64).unwrap();
        std::fs::write(x64.join("vmmate-helper.exe"), b"MZ").unwrap();
        std::fs::write(x64.join("vmmate_d3d.dll"), b"MZ").unwrap();
        rt.helpers.x64 = Some(x64.join("vmmate-helper.exe"));
        // our Direct3D in the prefix, and Wine's copies the d3d8/ddraw layers wrap
        let s32 = dir.join("drive_c/windows/system32");
        std::fs::create_dir_all(&s32).unwrap();
        for f in [
            "vmmate_d3d.dll",
            "d3d8_wine.dll",
            "ddraw_wine.dll",
            "d3d9_wine.dll",
        ] {
            std::fs::write(s32.join(f), b"MZ").unwrap();
        }
        let meta = rt.meta(&id).unwrap();
        let key = |cmd: &EngineCmd| {
            let env: Vec<(std::ffi::OsString, std::ffi::OsString)> =
                cmd.env.iter().map(|(k, v)| (k.into(), v.clone())).collect();
            warm::launch_key("prof", &env, &meta.services, meta.egress.as_deref())
        };
        let boot_exe = "C:\\windows\\system32\\cmd.exe";
        let game = "C:\\Games\\game.exe";
        // what preboot_inner offers
        let lopts = rt.unnamed_launch_options(&meta.dir).unwrap();
        let (offer, ..) = rt
            .command_for(
                &id,
                &meta,
                boot_exe,
                &[],
                &lopts,
                None,
                rt.d3d12_when_free(&dir, lopts.d3d12),
            )
            .unwrap();
        // a launch through the MCP tool's options and Runtime::launch's steps
        let launch = |a: Value| {
            let o = crate::mcp::run_options(&a, false).unwrap();
            let o = rt.display_for_engine(&rt.presented_launch(&o, &meta.dir));
            rt.run_command(&id, &meta, game, &[], &o, None, None)
                .unwrap()
                .0
        };
        let default = launch(json!({"exe": game}));
        assert_eq!(
            key(&offer),
            key(&default),
            "a default launch adopts the pre-boot"
        );
        // an Inno Setup installer that admits only x64 hosts (apply_host_machine): engine patch
        // 0189 reads VMMATE_HOST_MACHINE in the calling process only, so it adopts too
        let mut inno = default.clone();
        inno.env.push((crate::inno::HOST_ENV.into(), "x64".into()));
        assert_eq!(
            key(&offer),
            key(&inno),
            "an x64-host installer adopts the pre-boot"
        );
        // the session's own command (preboot_inner's run options: Wine's Direct3D)
        let sopts = rt.display_for_engine(&RunOptions {
            display: Display::parse(None).unwrap(),
            d3d11: D3d11::parse(None).unwrap(),
            d3d9: D3d9::parse(None).unwrap(),
            d3d8: D3d9::parse(None).unwrap(),
            ddraw: D3d9::parse(None).unwrap(),
            warm: true,
            ..RunOptions::default()
        });
        let session = rt
            .run_command(&id, &meta, boot_exe, &[], &sopts, None, None)
            .unwrap()
            .0;
        let ov = |c: &EngineCmd| {
            c.env
                .iter()
                .find(|(k, _)| k == "WINEDLLOVERRIDES")
                .map(|(_, v)| v.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        if D3dDefault::from_env() == D3dDefault::Vmmate && !d3d_killed() {
            // the regression: the session's key was the one offered
            assert!(ov(&default).contains("d3d11"), "{}", ov(&default));
            assert!(!ov(&session).contains("d3d11"), "{}", ov(&session));
            assert_ne!(key(&session), key(&default));
        }
        // a launch that names other choices (a title's profile) runs cold
        let named = launch(json!({"exe": game, "d3d11": "wine", "d3d9": "wine"}));
        let other = launch(json!({"exe": game, "trace": "+seh"}));
        if D3dDefault::from_env() == D3dDefault::Vmmate && !d3d_killed() {
            assert_ne!(key(&offer), key(&named));
        }
        assert_ne!(key(&offer), key(&other));
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// flip-blockers (d2d-warm-headless): a run carrying the d2d1 route is warm-eligible unless
    /// VMMATE_WARM_D2D=0, and the route keys its session (run key and launch key), so routed and
    /// unrouted runs, or `ours` and `fx`, never share a session.
    #[test]
    fn d2d_route_is_warm_and_keys_the_session() {
        assert!(route_allows_warm(false, false));
        assert!(route_allows_warm(false, true));
        assert!(route_allows_warm(true, true));
        assert!(!route_allows_warm(true, false));
        let env = |d2d: Option<&str>| {
            let mut e: Vec<(std::ffi::OsString, std::ffi::OsString)> = vec![
                ("WINEPREFIX".into(), "/p".into()),
                ("WINEDLLOVERRIDES".into(), "winemenubuilder.exe=d".into()),
            ];
            if let Some(v) = d2d {
                e.push(("VMMATE_D2D".into(), v.into()));
            }
            e
        };
        let routed = |e: &[(std::ffi::OsString, std::ffi::OsString)]| {
            super::super::routes_d2d(&EngineCmd {
                program: "/x".into(),
                args: vec![],
                env: e
                    .iter()
                    .map(|(k, v)| (k.to_string_lossy().into_owned(), v.clone()))
                    .collect(),
            })
        };
        assert!(!routed(&env(None)));
        assert!(routed(&env(Some("ours"))));
        assert!(routed(&env(Some("fx"))));
        let keys = |d: Option<&str>| {
            (
                warm::session_key("prof", &env(d)),
                warm::launch_key("prof", &env(d), "svc", None),
            )
        };
        let (none, ours, fx) = (keys(None), keys(Some("ours")), keys(Some("fx")));
        assert_eq!(ours, keys(Some("ours")));
        for (a, b) in [(&none, &ours), (&none, &fx), (&ours, &fx)] {
            assert_ne!(a.0, b.0);
            assert_ne!(a.1, b.1);
        }
        // not an app-only variable: a pre-boot without the route is never adopted by a routed
        // launch (and the other way round)
        assert!(!warm::app_only_var("VMMATE_D2D"));
    }

    /// Review finding (inst-v1b): wait_children is never silently dropped by a warm run.
    #[test]
    fn wait_children_runs_cold() {
        let opts = RunOptions {
            warm: true,
            ..RunOptions::default()
        };
        assert!(warm_by_options(&opts));
        let opts = RunOptions {
            wait_children: true,
            ..opts
        };
        assert!(!warm_by_options(&opts));
    }

    fn dead_marker() -> warm::Marker {
        warm::Marker {
            session: "s".into(),
            controller_pid: i32::MAX - 7,
            controller_start: Some((1, 1)),
            server_pid: None,
            server_start: None,
        }
    }

    #[test]
    fn reap_removes_a_dead_controllers_marker_only_with_the_lock() {
        let (rt, id, _dir, root) = test_runtime("warm-reap");
        let mp = warm::marker_path(&rt.envs_root(), &id);
        // another controller holds the environment: the marker is left (N1)
        warm::write_marker(&mp, &dead_marker()).unwrap();
        let held = acquire_lock(&rt.envs_root().join(format!("{id}.lock"))).unwrap();
        rt.warm_reap_markers();
        assert!(mp.exists(), "never reaped under another holder's lock");
        drop(held);
        // free: reaped, and the lock file names nobody afterwards
        let t = Instant::now();
        while mp.exists() && t.elapsed() < Duration::from_secs(2) {
            rt.warm_reap_markers();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!mp.exists());
        let lock_text = std::fs::read_to_string(rt.envs_root().join(format!("{id}.lock"))).unwrap();
        assert!(lock_text.trim().is_empty(), "{lock_text:?}");
        // a live controller's marker is left alone
        let me = std::process::id() as i32;
        let live = warm::Marker {
            controller_pid: me,
            controller_start: process_start(me),
            ..dead_marker()
        };
        warm::write_marker(&mp, &live).unwrap();
        rt.warm_reap_markers();
        assert!(mp.exists());
        drop(rt);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn another_controllers_warm_session_refuses_reads_that_start_processes() {
        let (rt, id, dir, root) = test_runtime("warm-read");
        let lock = rt.envs_root().join(format!("{id}.lock"));
        let held = acquire_lock(&lock).unwrap();
        // pretend the holder keeps a server running: a live marker
        let me = std::process::id() as i32;
        warm::write_marker(
            &warm::marker_path(&rt.envs_root(), &id),
            &warm::Marker {
                controller_pid: me,
                controller_start: process_start(me),
                ..dead_marker()
            },
        )
        .unwrap();
        // (the prefix is not running in this test, so the "nothing to read" answer comes
        // first; with a running prefix the warm answer applies; both refuse)
        assert!(rt.may_read(&id, &dir, true).is_err());
        assert!(
            rt.may_read(&id, &dir, false).is_ok(),
            "file reads stay allowed"
        );
        drop(held);
        drop(rt);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn second_run_rule_cap_and_forget() {
        let (rt, id, dir, root) = test_runtime("warm-cap");
        // no record and no slot users: a reservation succeeds up to the cap
        assert!(rt.warm_reserve(&id, true));
        assert!(rt.warm_reserve("aaaaaaaaaaaaaaaa", true));
        assert!(
            !rt.warm_reserve("bbbbbbbbbbbbbbbb", true),
            "cap of 2 pending"
        );
        assert!(
            !rt.warm_reserve("cccccccccccccccc", false),
            "a pre-boot never evicts"
        );
        lk(&rt.warm).pending.clear();
        // a cold end starts the second-run window
        rt.warm_note_end(&id, warm::now_ns());
        assert!(lk(&rt.warm).last_end.contains_key(&id));
        // forgetting a directory with no record is a no-op, and removes a stale marker
        let mp = warm::marker_path(&rt.envs_root(), &id);
        warm::write_marker(&mp, &dead_marker()).unwrap();
        rt.warm_end_id(&id, "test");
        assert!(!mp.exists());
        rt.warm_forget_dir(&dir);
        drop(rt);
        let _ = std::fs::remove_dir_all(root);
    }

    /// launch-perf2: an env_destroy dooms the environment at arrival and then waits behind the
    /// pre-boot's gate; the session's boot stops at its next step instead of booting first (it
    /// starts no host, so nothing is registered and no process runs).
    #[test]
    fn a_doomed_environment_starts_no_session() {
        let (rt, id, dir, root) = test_runtime("warm-doom");
        let spawner = ConfinedSpawner::new(&crate::policy::ProfileSpec {
            engine_root: root.join("engine"),
            env_root: dir.clone(),
            server_dir: root.join("server"),
            lock_dir: root.join("locks"),
            guest_dir: None,
            frames_dir: None,
            metal_cache: false,
            read_only: vec![],
            exit_log: None,
            host_exe: None,
            devices: vec![],
            capture: Default::default(),
            grants: Default::default(),
        })
        .unwrap();
        let cmd = EngineCmd {
            program: PathBuf::from("/bin/sh"),
            args: vec![],
            env: vec![],
        };
        rt.doom(&id);
        let log = root.join("session.log");
        let r = rt.warm_boot(
            &id,
            &dir,
            "s",
            &log,
            "k".into(),
            &spawner,
            Path::new("/bin/sh"),
            &cmd,
            0,
            None,
        );
        assert!(matches!(r, Err("gone")));
        assert!(!lk(&rt.hosts).contains_key(&id), "no host started");
        assert!(!warm::marker_path(&rt.envs_root(), &id).exists());
        // and the pre-boot itself refuses
        assert_eq!(rt.preboot(&id)["started"], false);
        drop(rt);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Train 75: env_create and env_reset clone a base whose system.reg has no Edge
    /// policy value, so with VMMATE_EDGE_NO_APPCONTAINER on (the default) the launch after the
    /// pre-boot found the policy stale and started cold: the pre-booted session was never
    /// adopted (e2e launch-adopt, server-log). The pre-boot writes it while nothing runs, so the
    /// launch's check (`policy_stale`, the one that forces it cold) passes. The boot itself
    /// needs an engine (e2e).
    #[test]
    fn a_preboot_writes_edges_policy_so_its_launch_can_adopt() {
        let (rt, id, dir, root) = test_runtime("preboot-edge");
        // a freshly reset environment: its base's system.reg, without the policy
        std::fs::write(
            dir.join("system.reg"),
            "WINE REGISTRY Version 2\n;; All keys relative to \\\\Machine\n\n#arch=win64\n\n[Software\\\\Wine] 1\n\"a\"=\"b\"\n",
        )
        .unwrap();
        let on = crate::edgeac::switch_on(std::env::var_os(crate::edgeac::SWITCH).as_deref());
        assert_eq!(crate::edgeac::policy_stale(on, &dir), on);
        let v = rt.preboot(&id);
        if !warm::preboot_on() || warm::window_s() == 0 {
            assert_eq!(v["skipped"], "off", "{v}");
        } else {
            assert!(!crate::edgeac::policy_stale(on, &dir), "{v}");
            assert_eq!(crate::edgeac::marked(&dir), on);
        }
        drop(rt);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_reservation_is_released_when_dropped() {
        let (rt, id, _dir, root) = test_runtime("warm-resv");
        assert!(rt.warm_reserve(&id, true));
        let r = Reservation {
            rt: &rt,
            id: id.clone(),
        };
        assert!(lk(&rt.warm).pending.contains(&id));
        drop(r); // a run that failed before its session started
        assert!(lk(&rt.warm).pending.is_empty());
        assert!(!lk(&rt.warm).has(&id));
        drop(rt);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Audit 2026-10-18 H2: the first time this controller takes an environment's lock, a
    /// session a dead controller kept there ends (its marker goes), before a read or a run
    /// could join its server.
    #[test]
    fn taking_an_environment_reaps_a_dead_controllers_session() {
        let (rt, id, _dir, root) = test_runtime("warm-h2");
        let mp = warm::marker_path(&rt.envs_root(), &id);
        warm::write_marker(&mp, &dead_marker()).unwrap();
        rt.lock_env(&id).unwrap();
        assert!(!mp.exists(), "reaped at the lock");
        drop(rt);
        // a live controller's marker (ours here) is never reaped at the lock: its warm code
        // owns it (review finding 3)
        let (rt, id, _dir, root2) = test_runtime("warm-h2b");
        let me = std::process::id() as i32;
        let mp = warm::marker_path(&rt.envs_root(), &id);
        warm::write_marker(
            &mp,
            &warm::Marker {
                controller_pid: me,
                controller_start: process_start(me),
                ..dead_marker()
            },
        )
        .unwrap();
        rt.lock_env(&id).unwrap();
        assert!(mp.exists(), "a live controller's session is left alone");
        drop(rt);
        let _ = std::fs::remove_dir_all(root2);
        let _ = std::fs::remove_dir_all(root);
    }

    /// launch-adopt: only a pre-boot's session, of the launch's own environment, that no run
    /// used, with the launch's own key.
    #[test]
    fn only_an_unused_preboot_with_the_launch_key_is_adopted() {
        assert_eq!(adopt_verdict(true, Some("k"), 0, "k"), Ok(()));
        assert_eq!(adopt_verdict(false, Some("k"), 0, "k"), Err("dir"));
        assert_eq!(
            adopt_verdict(true, None, 0, "k"),
            Err("not_preboot"),
            "a session a run started"
        );
        assert_eq!(adopt_verdict(true, Some("k"), 1, "k"), Err("used"));
        assert_eq!(adopt_verdict(true, Some("k"), 0, "k2"), Err("key"));
    }

    #[test]
    fn nothing_to_adopt_without_a_session_and_the_guard_leaves_a_doomed_env() {
        let (rt, id, dir, root) = test_runtime("warm-adopt");
        let meta = rt.meta(&id).unwrap();
        let cmd = EngineCmd {
            program: PathBuf::from("/bin/sh"),
            args: vec![],
            env: vec![],
        };
        let r = rt.warm_adopt(&id, &meta, &cmd, false).err();
        assert!(matches!(r, Some("none" | "off")), "{r:?}");
        // an armed guard on an environment with nothing running, and on a doomed one: no-ops
        drop(AdoptGuard::new(&rt, &id, &dir, true));
        rt.doom(&id);
        drop(AdoptGuard::new(&rt, &id, &dir, true));
        let mut g = AdoptGuard::new(&rt, &id, &dir, true);
        g.disarm();
        drop(g);
        drop(rt);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The adopted session's log (its boot and services) goes into the launch's engine log and
    /// its file goes with it.
    #[test]
    fn an_adopted_sessions_log_folds_into_the_launch_log() {
        use std::io::Write as _;
        let d = std::env::temp_dir().join(format!("vmm-adoptlog-{}", new_id()));
        std::fs::create_dir_all(&d).unwrap();
        let (sp, rp) = (d.join("session.log"), d.join("engine.log"));
        let slog = crate::logcap::CappedLog::create(&sp, 1 << 20).unwrap();
        let (w, r) = crate::logcap::pipe().unwrap();
        let spump = Arc::new(crate::logcap::Pump::start(r, slog, "test-slog").unwrap());
        let mut w = File::from(w);
        w.write_all(b"0024:err:boot line\n").unwrap();
        let (mut aw, run_pump) = engine_log_pipe(&rp).unwrap();
        aw.write_all(b"app line\n").unwrap();
        let a = AdoptedLog {
            pump: spump,
            path: sp.clone(),
        };
        a.fold_into(&run_pump);
        drop((aw, w));
        run_pump.drain(Duration::from_secs(2));
        drop(run_pump);
        let text = crate::logcap::read_engine_log(&rp);
        assert!(text.contains("app line"), "{text:?}");
        assert!(text.contains("0024:err:boot line"), "{text:?}");
        assert!(sp.exists());
        drop(a);
        assert!(!sp.exists(), "the session log goes with the launch");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn session_note_json() {
        let mut n = SessionNote::cold();
        assert_eq!(n.json(), json!({"mode": "cold"}));
        n.mode = "warm";
        n.id = "abc".into();
        n.run_index = 3;
        n.ended = Some("drift".into());
        assert_eq!(
            n.json(),
            json!({"mode": "warm", "id": "abc", "run_index": 3, "ended": "drift"})
        );
    }

    #[test]
    fn log_slices() {
        use std::io::Write as _;
        let p = std::env::temp_dir().join(format!("vmm-wlog-{}", new_id()));
        // a 1 MiB cap: compactions happen while the session writes
        // every line kept (they differ only in digits), the tail held in memory between writes
        let policy = crate::logcap::Policy {
            repeat_keep: 0,
            persist_every: Duration::from_secs(3600),
        };
        let log = crate::logcap::CappedLog::with_policy(&p, 1 << 20, policy).unwrap();
        let (w, r) = crate::logcap::pipe().unwrap();
        let pump = crate::logcap::Pump::start(r, log, "test-wlog").unwrap();
        let mut w = File::from(w);
        w.write_all(b"boot\n").unwrap();
        let from = log_len(&pump);
        assert_eq!(from, 5);
        w.write_all(b"err:during run\n").unwrap();
        assert_eq!(log_slice(&pump, from), "err:during run\n");
        assert_eq!(log_slice(&pump, 1 << 40), "");
        // well past the cap: the run's slice is still exactly what came after its start
        for i in 0..40_000 {
            writeln!(w, "{i:06} noise line of the session's services").unwrap();
        }
        assert!(
            pump.drain(Duration::from_secs(20)),
            "the session lines reached the log"
        );
        let from = log_len(&pump);
        assert!(pump.with_sink(|s| s.dropped()) > 0, "compacted");
        w.write_all(b"err:second run for 76561198012345678\n")
            .unwrap();
        assert_eq!(log_slice(&pump, from), "err:second run for <steamid>\n");
        drop((w, pump));
        let _ = std::fs::remove_file(p);
    }
}
