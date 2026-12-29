//! Store guard (LS3, `VMMATE_STORE_GUARD`, default off; docs/designs/store-guard.md): the
//! controller's side of crates/vmmate-storeguard, which holds every decision and is tested on
//! any host. Here: the launch hook, the looks at the client's windows, the rollback's files, the
//! dialog.
//!
//! - A launch of a store client (steam.exe, Battle.net Launcher.exe, EpicGamesLauncher.exe, ...):
//!   its version from its files; once per version that was seen working, an APFS clone of the
//!   client's own folders (games, saves and sign-in left out) as the rollback point; then a check
//!   of the start.
//! - The resident controller's timer looks every 3 s (status, windows, the client window's
//!   frame; slower after failed looks, and never past the client's ready time plus a minute)
//!   until the judge decides: works, or broken (no window in time, a crash loop of the client's
//!   own exes, a window that stays black), or no verdict (a game in front, a silent start).
//!   Broken after the client changed version: ask the person (`ask`, `1`, `auto`) and roll back
//!   on their click; only `auto-unproven` rolls back at once (until the false positives
//!   are proven fixed on the Mac), and a one-colour window is always asked about.
//! - The rollback stops the environment and puts the client's folders back from the rollback
//!   point, keeping games, saves and sign-in; Steam is then pinned with Valve's own steam.cfg
//!   for 14 days. Nothing in a client is patched or re-signed.
//! - State: `<home>/snapshots/<env>/storeguard/<store>.json` and the rollback points beside it
//!   (gone with the environment, as its snapshots).
//! - A rollback cut short is finished before the client may start again, and the launch is
//!   refused while it cannot be finished. With the switch off, a launch in an environment that
//!   has a record still finishes such a rollback and removes vmmate's Steam pin; an environment
//!   without a record is untouched.

use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use vmmate_storeguard as sg;
use vmmate_storeguard::fingerprint::Fingerprint;
use vmmate_storeguard::guard::{self, Decision, Mode, State, Unprotected};
use vmmate_storeguard::health::{Broken, Judge, Obs, Verdict, WindowObs};
use vmmate_storeguard::store::{self, PinKind, Spec, Store};

const DIR: &str = "storeguard";
/// A state file larger than this is not ours.
const STATE_MAX: u64 = 1 << 20;

struct Check {
    spec: &'static Spec,
    root: Vec<String>,
    judge: Judge,
    t0: Instant,
    next: Instant,
    /// Looks in a row that saw nothing (status or windows failed): the next waits longer.
    fails: u32,
}

const STORES: [Store; 6] = [
    Store::Steam,
    Store::Battlenet,
    Store::Epic,
    Store::Ea,
    Store::Ubisoft,
    Store::Gog,
];

/// A question shown to the person; `answer` once they clicked.
struct Pending {
    store: Store,
    answer: Option<bool>,
}

static CHECKS: Mutex<BTreeMap<String, Check>> = Mutex::new(BTreeMap::new());
static PENDING: Mutex<BTreeMap<String, Pending>> = Mutex::new(BTreeMap::new());
static TICKING: AtomicBool = AtomicBool::new(false);

/// The switch, read at each use (the controller's environment).
pub(crate) fn mode() -> Mode {
    Mode::parse(std::env::var(guard::SWITCH).ok().as_deref())
}

/// Whether the switch is on (the MCP tool is listed and acts only then).
pub fn store_guard_on() -> bool {
    mode() != Mode::Off
}

/// The program a crash report names (its `Process:` line), read from the report's first bytes.
fn crash_program(p: &Path) -> Option<String> {
    let f = sg::fingerprint::open_nofollow(p).ok()?;
    let mut b = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(f, 4096), &mut b).ok()?;
    crate::crash::program(&String::from_utf8_lossy(&b))
}

/// How soon the resident controller's timer should look again: None when nothing is checked or
/// answered.
pub fn store_guard_due_in() -> Option<Duration> {
    if lk(&PENDING).values().any(|p| p.answer.is_some()) {
        return Some(Duration::ZERO);
    }
    let now = Instant::now();
    lk(&CHECKS)
        .values()
        .map(|c| c.next.saturating_duration_since(now))
        .min()
}

/// The environment stopped (the person or an agent closed it): its check ends without a verdict.
pub(crate) fn cancel(id: &str) {
    lk(&CHECKS).remove(id);
}

fn secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn store_name(s: Store) -> &'static str {
    match s {
        Store::Steam => "steam",
        Store::Battlenet => "battlenet",
        Store::Epic => "epic",
        Store::Ea => "ea",
        Store::Ubisoft => "ubisoft",
        Store::Gog => "gog",
    }
}

fn parse_store(s: &str) -> Option<Store> {
    STORES.into_iter().find(|x| store_name(*x) == s)
}

/// clonefile(2) and renamex_np(RENAME_SWAP), as the environment snapshots use.
struct MacFs;

impl sg::restore::Fs for MacFs {
    fn clone_tree(&self, src: &Path, dst: &Path) -> std::io::Result<()> {
        crate::env::clone_tree(src, dst).map_err(|e| std::io::Error::other(e.to_string()))
    }
    fn swap(&self, a: &Path, b: &Path) -> std::io::Result<()> {
        let c = |p: &Path| {
            std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(p.as_os_str()))
                .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))
        };
        env_snap::swap_dirs(&c(a)?, &c(b)?)
    }
}

/// A notice the person reads (no button but OK); off the calling thread.
fn tell(title: String, body: String) {
    #[cfg(target_os = "macos")]
    std::thread::spawn(move || {
        use crate::urlbroker::cf;
        let (Some(t), Some(b)) = (cf::Str::new(&title), cf::Str::new(&body)) else {
            return;
        };
        // SAFETY: valid CFStrings; null icon, sound, localization and default button (OK).
        unsafe {
            cf::CFUserNotificationDisplayNotice(
                120.0,
                cf::ALERT_NOTE,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                t.0,
                b.0,
                std::ptr::null(),
            )
        };
    });
    #[cfg(not(target_os = "macos"))]
    let _ = (title, body);
}

/// Asks the person (blocks up to 10 minutes): Some(true) "Roll back", Some(false) "Keep this
/// version", None no answer.
fn ask(title: &str, body: &str) -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        use crate::urlbroker::cf;
        let (Some(t), Some(b), Some(yes), Some(no)) = (
            cf::Str::new(title),
            cf::Str::new(body),
            cf::Str::new(sg::copy::ROLL_BACK),
            cf::Str::new(sg::copy::KEEP),
        ) else {
            return None;
        };
        let mut response: cf::CFOptionFlags = 0;
        // SAFETY: valid CFStrings and an out pointer; null icon, sound and localization.
        let r = unsafe {
            cf::CFUserNotificationDisplayAlert(
                600.0,
                cf::ALERT_CAUTION,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                t.0,
                b.0,
                yes.0,
                no.0,
                std::ptr::null(),
                &mut response,
            )
        };
        // default (0) Roll back, alternate (1) Keep; a timeout or cancel (3) is no answer
        match (r, response & cf::RESPONSE_MASK) {
            (0, 0) => Some(true),
            (0, cf::RESPONSE_ALTERNATE) => Some(false),
            _ => None,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (title, body);
        None
    }
}

impl Runtime {
    fn sg_dir(&self, id: &str) -> PathBuf {
        self.snapshots_root(id).join(DIR)
    }

    fn sg_point(&self, id: &str, s: Store, tag: &str) -> PathBuf {
        self.sg_dir(id).join(store_name(s)).join(tag)
    }

    /// The folder for this store's state and rollback points, made private (0700) and checked
    /// for links on the way.
    fn sg_ensure(&self, id: &str, s: Store) -> Result<PathBuf> {
        use std::os::unix::fs::DirBuilderExt as _;
        let d = self.sg_dir(id).join(store_name(s));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&d)
            .map_err(|e| Error::io_path("create", &d, e))?;
        crate::env::no_symlinks_in_parents(&self.home, &d)?;
        Ok(d)
    }

    /// A store's record: None when there is none; an error when it is there and unreadable
    /// (never silently replaced: it may hold an unfinished rollback's journal).
    fn sg_read(&self, id: &str, s: Store) -> std::result::Result<Option<State>, String> {
        let p = self.sg_dir(id).join(format!("{}.json", store_name(s)));
        let f = match sg::fingerprint::open_nofollow(&p) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("open {}: {e}", p.display())),
        };
        let mut b = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(f, STATE_MAX + 1), &mut b)
            .map_err(|e| format!("read {}: {e}", p.display()))?;
        if b.len() as u64 > STATE_MAX {
            return Err(format!("{} is larger than {STATE_MAX} bytes", p.display()));
        }
        serde_json::from_slice(&b)
            .map(Some)
            .map_err(|e| format!("{}: {e}", p.display()))
    }

    /// The record of this client folder. Another folder of the same store (a second Steam
    /// installed elsewhere) starts its own record, unless the other's rollback is unfinished.
    fn sg_load(&self, id: &str, spec: &Spec, root: &[String]) -> Result<State> {
        match self.sg_read(id, spec.store) {
            Ok(Some(s)) if s.store == Some(spec.store) && s.root == root => Ok(s),
            Ok(Some(s)) if s.journal.is_some() => Err(Error::Busy(format!(
                "store guard: a rollback of {} in {id} ({}) is not finished",
                spec.name,
                s.root.join("/")
            ))),
            Ok(_) => Ok(State::new(spec.store, root)),
            Err(e) => Err(Error::InvalidArgument(format!("store guard record: {e}"))),
        }
    }

    fn sg_save(&self, id: &str, st: &State) -> Result<()> {
        let Some(s) = st.store else { return Ok(()) };
        self.sg_ensure(id, s)?;
        let p = self.sg_dir(id).join(format!("{}.json", store_name(s)));
        let body = serde_json::to_vec_pretty(st)
            .map_err(|e| Error::InvalidArgument(format!("store guard state: {e}")))?;
        crate::policy::write_durable(&p, &body)?;
        let _ = std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600));
        Ok(())
    }

    fn sg_point_ok(&self, id: &str, st: &State) -> bool {
        match (st.store, &st.snapshot) {
            (Some(s), Some(r)) => sg::snapshot::complete(&self.sg_point(id, s, &r.id)),
            _ => false,
        }
    }

    /// The launch's last step, once the client is live: its start is checked from now on.
    pub(crate) fn store_guard_watch(&self, id: &str, exe: &str, args: &[String]) -> bool {
        if mode() == Mode::Off || crate::steamlogin::designated(&self.home).as_deref() == Some(id) {
            return false;
        }
        let Some((spec, root)) = store::identify(exe) else {
            return false;
        };
        let now = Instant::now();
        lk(&CHECKS).insert(
            id.to_string(),
            Check {
                spec,
                root,
                judge: Judge::new(spec, store::start_kind(args)),
                t0: now,
                next: now + Duration::from_millis(sg::health::TICK_MS),
                fails: 0,
            },
        );
        true
    }

    /// The launch hook (before the client starts; the environment's lock is held): a rollback
    /// cut short finished (the launch is refused while it cannot be), the rollback point when one
    /// is owed, an expired pin removed. With the switch off: only an environment that has a
    /// record is looked at (its unfinished rollback finished, vmmate's pin removed); None when
    /// nothing was done, so the launch result is unchanged.
    pub(crate) fn store_guard_at_start(
        &self,
        id: &str,
        meta: &EnvMeta,
        exe: &str,
    ) -> Result<Option<Value>> {
        self.sg_at_start(id, meta, exe, mode())
    }

    /// Stops the environment and finishes (or runs) the rollback in `st`'s journal, saving the
    /// record either way.
    fn sg_finish(
        &self,
        id: &str,
        meta: &EnvMeta,
        spec: &Spec,
        root: &[String],
        st: &mut State,
    ) -> Result<Value> {
        self.warm_end_id(id, "store guard rollback");
        self.discard_processes(&meta.dir);
        self.stop_env(id, &meta.dir)?;
        let v = self.sg_restore(id, meta, spec, root, st)?;
        self.sg_save(id, st)?;
        Ok(v)
    }

    /// A rollback the record holds, finished; an error refuses the launch (a client started on a
    /// half-restored folder recreates its own empty folders over the person's).
    fn sg_finish_journal(
        &self,
        id: &str,
        meta: &EnvMeta,
        spec: &Spec,
        st: &mut State,
    ) -> Result<Option<Value>> {
        if st.journal.is_none() {
            return Ok(None);
        }
        let root = st.root.clone();
        self.sg_finish(id, meta, spec, &root, st)
            .map(Some)
            .map_err(|e| {
                Error::Busy(format!(
                    "{} in {id}: putting back its earlier version is not finished ({e}); it stays \
                     closed until that is done",
                    spec.name
                ))
            })
    }

    /// Every unfinished rollback of the environment's clients, finished. A record that cannot be
    /// read may hold one, so it refuses the launch too; it is never replaced.
    fn sg_finish_all(&self, id: &str, meta: &EnvMeta) -> Result<Vec<Value>> {
        if std::fs::symlink_metadata(self.sg_dir(id)).is_err() {
            return Ok(vec![]);
        }
        let mut done = vec![];
        for s in STORES {
            let mut st = match self.sg_read(id, s) {
                Ok(Some(st)) => st,
                Ok(None) => continue,
                Err(e) => {
                    return Err(Error::Busy(format!(
                        "store guard: {e}; it may hold an unfinished rollback, so nothing starts \
                         in {id} until the record is readable again or removed"
                    )));
                }
            };
            if let Some(v) = self.sg_finish_journal(id, meta, store::spec(s), &mut st)? {
                done.push(json!({"store": store_name(s), "rollback": v}));
            }
        }
        Ok(done)
    }

    /// The switch is off: an environment with records gets its unfinished rollbacks finished and
    /// vmmate's Steam pin removed (a pin must not outlive the switch).
    fn sg_off(&self, id: &str, meta: &EnvMeta) -> Result<Option<Value>> {
        if std::fs::symlink_metadata(self.sg_dir(id)).is_err() {
            return Ok(None);
        }
        let mut done = vec![];
        for s in STORES {
            let Ok(Some(mut st)) = self.sg_read(id, s) else {
                continue;
            };
            let spec = store::spec(s);
            if let Some(v) = self.sg_finish_journal(id, meta, spec, &mut st)? {
                done.push(json!({"store": store_name(s), "finished_rollback": v}));
            }
            if st.pin.is_some() {
                let removed = match self.sg_root(meta, &st.root) {
                    Some(r) if spec.pin == PinKind::SteamCfg => {
                        sg::pin::unpin_steam(&r).unwrap_or(false)
                    }
                    _ => false,
                };
                guard::unpinned(&mut st, secs());
                let saved = self.sg_save(id, &st).err().map(|e| e.to_string());
                done.push(
                    json!({"store": store_name(s), "unpinned": removed, "state_error": saved}),
                );
            }
        }
        Ok((!done.is_empty()).then(|| json!({"mode": Mode::Off, "done": done})))
    }

    fn sg_at_start(
        &self,
        id: &str,
        meta: &EnvMeta,
        exe: &str,
        mode: Mode,
    ) -> Result<Option<Value>> {
        if mode == Mode::Off {
            return self.sg_off(id, meta);
        }
        // every launch here, client or not: an unfinished rollback is finished first
        let finished = self.sg_finish_all(id, meta)?;
        let Some((spec, root)) = store::identify(exe) else {
            return Ok((!finished.is_empty())
                .then(|| json!({"mode": mode, "finished_rollback": finished})));
        };
        if crate::steamlogin::designated(&self.home).as_deref() == Some(id) {
            return Ok(Some(
                json!({"store": store_name(spec.store), "skipped": "the Steam sign-in environment is never guarded (it holds the developer's Steam login)"}),
            ));
        }
        let t0 = Instant::now();
        let t = secs();
        let drive_c = meta.dir.join("drive_c");
        let mut out = json!({"store": store_name(spec.store), "mode": mode});
        let skip = |mut out: Value, why: String| {
            out["skipped"] = json!(why);
            out["ms"] = json!(t0.elapsed().as_secs_f64() * 1000.0);
            Ok(Some(out))
        };
        if !finished.is_empty() {
            out["finished_rollback"] = json!(finished);
        }
        let mut st = self.sg_load(id, spec, &root)?;
        // only a folder holding the client's own install layout is guarded
        if let Err(e) = store::check_root(&drive_c, spec, &root) {
            return skip(out, e);
        }
        let fp = sg::fingerprint::fingerprint(spec, &drive_c, &root);
        let held = self.sg_point_ok(id, &st);
        let plan = guard::plan_start(&st, spec, &fp, held, t);
        if plan.unpin {
            if spec.pin == PinKind::SteamCfg
                && let Some(r) = self.sg_root(meta, &root)
            {
                out["unpinned"] = json!(sg::pin::unpin_steam(&r).unwrap_or(false));
            }
            guard::unpinned(&mut st, t);
        }
        if let Some(reason) = plan.snapshot {
            out["snapshot"] = match self.sg_take(id, spec, &root, &drive_c, &fp, &mut st, t) {
                Ok(v) => {
                    let mut v = v;
                    v["reason"] = json!(reason);
                    v
                }
                Err(e) => json!({"error": e}),
            };
        }
        if let Err(e) = self.sg_save(id, &st) {
            out["state_error"] = json!(e.to_string());
        }
        out["version"] = json!(fp.label());
        out["ms"] = json!(t0.elapsed().as_secs_f64() * 1000.0);
        Ok(Some(out))
    }

    /// The client's root folder on the host side (no link on the way).
    fn sg_root(&self, meta: &EnvMeta, root: &[String]) -> Option<PathBuf> {
        let comps: Vec<&str> = root.iter().map(String::as_str).collect();
        sg::fingerprint::resolve(&meta.dir.join("drive_c"), &comps).filter(|p| p.is_dir())
    }

    /// Takes the rollback point (the client's folders) and drops the older ones of this store.
    #[allow(
        clippy::too_many_arguments,
        reason = "one call site, the launch hook's values"
    )]
    fn sg_take(
        &self,
        id: &str,
        spec: &Spec,
        root: &[String],
        drive_c: &Path,
        fp: &Fingerprint,
        st: &mut State,
        t: u64,
    ) -> std::result::Result<Value, String> {
        let t0 = Instant::now();
        self.ensure_space().map_err(|e| e.to_string())?;
        let dir = self.sg_ensure(id, spec.store).map_err(|e| e.to_string())?;
        let tag = crate::env::new_id();
        let dest = dir.join(&tag);
        if let Err(e) = sg::snapshot::take(&MacFs, drive_c, spec, root, &dest) {
            let _ = std::fs::remove_dir_all(&dest);
            return Err(e);
        }
        guard::snapshot_taken(st, &tag, fp, t);
        let mut dropped = 0;
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let n = e.file_name();
                if n != std::ffi::OsStr::new(&tag) && e.file_type().is_ok_and(|t| t.is_dir()) {
                    let _ = std::fs::remove_dir_all(e.path());
                    dropped += 1;
                }
            }
        }
        Ok(json!({"id": tag, "version": fp.label(), "dropped": dropped,
                  "ms": t0.elapsed().as_secs_f64() * 1000.0}))
    }

    /// Runs (or finishes) the client-scoped rollback; the environment must be stopped. The
    /// journal is saved before anything changes (a failed save stops it) and stays in the record
    /// until every folder is done; a step already swapped finishes even when its rollback point
    /// is gone, so the person's entries never stay in the set-aside folder.
    fn sg_restore(
        &self,
        id: &str,
        meta: &EnvMeta,
        spec: &Spec,
        root: &[String],
        st: &mut State,
    ) -> Result<Value> {
        let mut j = match st.journal.clone() {
            Some(j) => j,
            None => {
                let snap = st.snapshot.clone().ok_or_else(|| {
                    Error::NotFound(format!("no rollback point of {} in {id}", spec.name))
                })?;
                if !sg::snapshot::complete(&self.sg_point(id, spec.store, &snap.id)) {
                    return Err(Error::NotFound(format!(
                        "the rollback point of {} in {id} is gone",
                        spec.name
                    )));
                }
                sg::restore::plan(
                    spec,
                    &meta.dir.join("drive_c"),
                    root,
                    &snap.id,
                    &crate::env::new_id(),
                )
                .map_err(Error::InvalidArgument)?
            }
        };
        let point = self.sg_point(id, spec.store, &j.snapshot);
        let snap_c = sg::snapshot::complete(&point).then(|| point.join("drive_c"));
        let to = st
            .snapshot
            .as_ref()
            .filter(|s| s.id == j.snapshot)
            .map(|s| s.fp.label());
        let t0 = Instant::now();
        let rep = sg::restore::run(
            &MacFs,
            snap_c.as_deref(),
            &meta.dir.join("drive_c"),
            &mut j,
            &mut |j| {
                st.journal = Some(j.clone());
                self.sg_save(id, st).map_err(|e| e.to_string())
            },
        )
        .map_err(Error::CloneFailed)?;
        // the client's old files run again: nothing translated from the new ones is reused
        crate::policy::remove_x86_tc_secret(&self.home, &meta.dir);
        st.journal = None;
        Ok(json!({"report": rep, "to": to,
                  "ms": t0.elapsed().as_secs_f64() * 1000.0}))
    }

    /// Stops the environment, rolls the client back, pins it where it can be pinned.
    fn sg_rollback(&self, id: &str, spec: &'static Spec, root: &[String]) -> Result<Value> {
        let meta = self.meta(id)?;
        self.lock_env(id)?;
        self.ensure_space()?;
        let drive_c = meta.dir.join("drive_c");
        let mut st = self.sg_load(id, spec, root)?;
        store::check_root(&drive_c, spec, root).map_err(Error::InvalidArgument)?;
        if !self.sg_point_ok(id, &st) {
            return Err(Error::NotFound(format!(
                "no rollback point of {} in environment {id}",
                spec.name
            )));
        }
        cancel(id);
        self.warm_end_id(id, "store guard rollback");
        self.discard_processes(&meta.dir);
        self.stop_env(id, &meta.dir)?;
        let bad = sg::fingerprint::fingerprint(spec, &drive_c, root);
        let mut out = self.sg_restore(id, &meta, spec, root, &mut st)?;
        let t = secs();
        let mut pinned = false;
        if let Some(pin) = guard::rolled_back(&mut st, spec, &bad, t) {
            out["pin"] = match self.sg_root(&meta, root).map(|r| sg::pin::pin_steam(&r)) {
                Some(Ok(p @ (sg::pin::Pinned::Written | sg::pin::Pinned::Already))) => {
                    let until = pin.until;
                    guard::pinned(&mut st, pin);
                    pinned = true;
                    json!({"result": format!("{p:?}"), "until": until})
                }
                // the person's own steam.cfg: left as it is, and nothing is promised
                Some(Ok(p)) => json!({"result": format!("{p:?}")}),
                Some(Err(e)) => json!({"error": e.to_string()}),
                None => json!({"error": "the client folder is gone"}),
            };
        }
        out["pinned"] = json!(pinned);
        self.sg_save(id, &st)?;
        out["env"] = json!(id);
        out["store"] = json!(store_name(spec.store));
        out["from"] = json!(bad.label());
        Ok(out)
    }

    /// One look at the environment for its check; None when nothing could be seen this time.
    fn sg_look(&self, id: &str, chk: &Check) -> Option<Obs> {
        let status = self.status(Some(id), None).ok()?;
        let s = &status["status"][0];
        let running = matches!(
            s["state"].as_str(),
            Some("spawning" | "running" | "background" | "stopping")
        );
        // only the client's own exes' crashes count (not a game's, not a helper's)
        let crashes = s["crash"]["reports"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|p| {
                crash_program(Path::new(p))
                    .is_some_and(|n| chk.spec.exe_names().any(|e| e.eq_ignore_ascii_case(&n)))
            })
            .count() as u32;
        // a failed windows call is not "no window" (launchers.py, Rockstar 2026-11-05),
        // except NotRunning (the environment has stopped, so it has no windows)
        let wins = match self.windows(id) {
            Ok(w) => w,
            Err(Error::NotRunning(_)) => json!([]),
            Err(_) => return None,
        };
        let mut windows: Vec<(Option<i64>, WindowObs)> = wins
            .as_array()
            .into_iter()
            .flatten()
            .map(|w| {
                let r: Vec<i64> = w["rect"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_i64).collect())
                    .unwrap_or_default();
                let (width, height) = if r.len() == 4 {
                    (
                        (r[2] - r[0]).clamp(0, 1 << 20) as u32,
                        (r[3] - r[1]).clamp(0, 1 << 20) as u32,
                    )
                } else {
                    (0, 0)
                };
                (
                    w["hwnd"].as_i64(),
                    WindowObs {
                        title: w["title"].as_str().unwrap_or("").to_string(),
                        width,
                        height,
                        visible: w["visible"].as_bool().unwrap_or(false),
                        frame: None,
                    },
                )
            })
            .collect();
        // the frame of the window the judge would pick: the largest that counts
        if let Some((Some(h), w)) = windows
            .iter_mut()
            .filter(|(_, w)| chk.judge.counts(w))
            .max_by_key(|(_, w)| u64::from(w.width) * u64::from(w.height))
            .map(|(h, w)| (*h, w))
            && let Some((rgb, fw, fh, _, _)) = self.frame_capture(id, h, false)
        {
            w.frame = sg::health::classify(fw, fh, &rgb);
        }
        Some(Obs {
            at_ms: chk.t0.elapsed().as_millis() as u64,
            running,
            windows: windows.into_iter().map(|(_, w)| w).collect(),
            crashes,
        })
    }

    /// The resident controller's timer: answers the person gave, then one look per check that is
    /// due. `pass` gives the environment's exclusive gate when no call holds it.
    pub fn store_guard_tick(&self, pass: impl Fn(&str) -> Option<crate::gate::Pass>) {
        if TICKING.swap(true, Ordering::SeqCst) {
            return;
        }
        let answered: Vec<(String, Store, bool)> = lk(&PENDING)
            .iter()
            .filter_map(|(id, p)| Some((id.clone(), p.store, p.answer?)))
            .collect();
        for (id, s, yes) in answered {
            let Some(gate) = pass(&id) else { continue };
            lk(&PENDING).remove(&id);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.sg_answer(&id, s, yes)
            }));
            drop(gate);
        }
        let now = Instant::now();
        let due: Vec<String> = lk(&CHECKS)
            .iter()
            .filter(|(_, c)| c.next <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            let Some(gate) = pass(&id) else { continue };
            let Some(mut chk) = lk(&CHECKS).remove(&id) else {
                continue;
            };
            if Self::validate_id(&id).is_err() || !self.meta_path(&id).exists() {
                continue;
            }
            let look =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.sg_look(&id, &chk)))
                    .ok()
                    .flatten();
            let verdict = match look {
                Some(o) => {
                    chk.fails = 0;
                    chk.judge.observe(&o).cloned()
                }
                None => {
                    chk.fails = chk.fails.saturating_add(1);
                    None
                }
            };
            match verdict {
                Some(v) => {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.sg_verdict(&id, chk.spec, &chk.root, &v)
                    }));
                }
                // looks that keep failing back off (3 s, 6 s, ... 96 s) and end without a verdict
                // a minute after the client's ready time
                None if chk.t0.elapsed() > Duration::from_secs(chk.spec.ready_s + 60) => {}
                None => {
                    let wait = sg::health::TICK_MS << chk.fails.min(5);
                    chk.next = Instant::now() + Duration::from_millis(wait);
                    lk(&CHECKS).entry(id).or_insert(chk);
                }
            }
            drop(gate);
        }
        TICKING.store(false, Ordering::SeqCst);
    }

    fn sg_verdict(&self, id: &str, spec: &'static Spec, root: &[String], v: &Verdict) {
        let Ok(meta) = self.meta(id) else { return };
        let now = sg::fingerprint::fingerprint(spec, &meta.dir.join("drive_c"), root);
        let Ok(mut st) = self.sg_load(id, spec, root) else {
            return;
        };
        let held = self.sg_point_ok(id, &st);
        let d = guard::on_verdict(&mut st, mode(), &now, v, held, secs());
        let _ = self.sg_save(id, &st);
        match d {
            Decision::Fine { .. } | Decision::NoVerdict => {}
            Decision::Unprotected {
                reason: Unprotected::NoSnapshot,
                why,
            } => tell(
                sg::copy::title(spec.name),
                sg::copy::no_rollback(spec.name, &why),
            ),
            Decision::Unprotected { .. } => {}
            Decision::Rollback {
                auto: true, why, ..
            } => self.sg_auto(id, spec, root, &why),
            Decision::Rollback {
                auto: false, why, ..
            } => {
                lk(&PENDING).insert(
                    id.to_string(),
                    Pending {
                        store: spec.store,
                        answer: None,
                    },
                );
                let id = id.to_string();
                let (title, body) = (sg::copy::title(spec.name), sg::copy::ask(spec.name, &why));
                std::thread::spawn(move || {
                    let a = ask(&title, &body);
                    let mut p = lk(&PENDING);
                    match a {
                        Some(yes) => {
                            if let Some(e) = p.get_mut(&id) {
                                e.answer = Some(yes);
                            }
                        }
                        None => {
                            p.remove(&id);
                        }
                    }
                });
            }
        }
    }

    fn sg_auto(&self, id: &str, spec: &'static Spec, root: &[String], why: &Broken) {
        match self.sg_rollback(id, spec, root) {
            Ok(v) => {
                // the days are promised only when the pin was written
                let days = (v["pinned"] == json!(true)).then_some(guard::PIN_DAYS);
                tell(
                    sg::copy::title(spec.name),
                    sg::copy::rolled_back(spec.name, why, days),
                )
            }
            Err(e) => {
                let unchanged = self
                    .sg_load(id, spec, root)
                    .is_ok_and(|st| st.journal.is_none());
                eprintln!("vmmate store guard: rollback of {} in {id}: {e}", spec.name);
                tell(
                    sg::copy::title(spec.name),
                    sg::copy::failed(spec.name, unchanged),
                );
            }
        }
    }

    fn sg_answer(&self, id: &str, s: Store, yes: bool) {
        let Some((spec, root)) = self.sg_known(id, s) else {
            return;
        };
        if yes {
            let Ok(st) = self.sg_load(id, spec, &root) else {
                return;
            };
            let why = st
                .bad
                .last()
                .map(|b| b.why.clone())
                .unwrap_or(Broken::NoWindow {
                    waited_s: 0,
                    exited: false,
                });
            self.sg_auto(id, spec, &root, &why);
        } else if let Ok(meta) = self.meta(id)
            && let Ok(mut st) = self.sg_load(id, spec, &root)
        {
            let now = sg::fingerprint::fingerprint(spec, &meta.dir.join("drive_c"), &root);
            guard::declined(&mut st, &now, secs());
            let _ = self.sg_save(id, &st);
        }
    }

    /// The spec and root a store's record names in an environment.
    fn sg_known(&self, id: &str, s: Store) -> Option<(&'static Spec, Vec<String>)> {
        let st = self.sg_read(id, s).ok()??;
        (st.store == Some(s) && !st.root.is_empty()).then(|| (store::spec(s), st.root))
    }

    /// `store_guard`: `status` (default) lists what the guard keeps for the environment's
    /// clients; `rollback` puts the client back to its rollback point (stops the environment);
    /// `keep` keeps the version there is now (no more questions about it); `unpin` lets a pinned
    /// Steam update again. Refused while the switch is off (the tool is not listed then).
    pub fn store_guard(&self, id: &str, action: &str, s: Option<&str>) -> Result<Value> {
        self.store_guard_in(id, action, s, mode())
    }

    fn store_guard_in(&self, id: &str, action: &str, s: Option<&str>, mode: Mode) -> Result<Value> {
        if mode == Mode::Off {
            return Err(Error::InvalidArgument(format!(
                "the store guard is off ({} is not set)",
                guard::SWITCH
            )));
        }
        let meta = self.meta(id)?;
        let known: Vec<Store> = STORES
            .into_iter()
            .filter(|x| self.sg_known(id, *x).is_some())
            .collect();
        if action == "status" {
            let mut clients = vec![];
            for x in &known {
                if let Some((spec, root)) = self.sg_known(id, *x) {
                    let st = self.sg_load(id, spec, &root)?;
                    let now = sg::fingerprint::fingerprint(spec, &meta.dir.join("drive_c"), &root);
                    clients.push(json!({"store": store_name(*x), "now": now.label(),
                        "rollback_point": self.sg_point_ok(id, &st).then(|| st.snapshot.as_ref().map(|s| s.fp.label())),
                        "checking": lk(&CHECKS).contains_key(id), "asking": lk(&PENDING).contains_key(id),
                        "record": st}));
                }
            }
            return Ok(json!({"env": id, "mode": mode, "clients": clients}));
        }
        let pick = match s {
            Some(n) => parse_store(n)
                .filter(|x| known.contains(x))
                .ok_or_else(|| {
                    Error::NotFound(format!("no store guard record of {n:?} in {id}"))
                })?,
            None => match known.as_slice() {
                [one] => *one,
                [] => return Err(Error::NotFound(format!("no store guard record in {id}"))),
                _ => {
                    return Err(Error::InvalidArgument(
                        "several store clients here: name one with store".into(),
                    ));
                }
            },
        };
        let (spec, root) = self
            .sg_known(id, pick)
            .ok_or_else(|| Error::NotFound(format!("no store guard record in {id}")))?;
        let t = secs();
        match action {
            "rollback" => self.sg_rollback(id, spec, &root),
            "keep" => {
                let mut st = self.sg_load(id, spec, &root)?;
                let now = sg::fingerprint::fingerprint(spec, &meta.dir.join("drive_c"), &root);
                guard::declined(&mut st, &now, t);
                lk(&PENDING).remove(id);
                self.sg_save(id, &st)?;
                Ok(json!({"env": id, "store": store_name(pick), "kept": now.label()}))
            }
            "unpin" => {
                self.lock_env(id)?;
                let mut st = self.sg_load(id, spec, &root)?;
                let removed = match self.sg_root(&meta, &root) {
                    Some(r) if spec.pin == PinKind::SteamCfg => {
                        sg::pin::unpin_steam(&r).map_err(|e| Error::io("unpin", e))?
                    }
                    _ => false,
                };
                guard::unpinned(&mut st, t);
                self.sg_save(id, &st)?;
                Ok(json!({"env": id, "store": store_name(pick), "unpinned": removed}))
            }
            o => Err(Error::InvalidArgument(format!(
                "action {o:?}: status, rollback, keep or unpin"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_storeguard::health::Frame;

    fn put(base: &Path, rel: &str, body: &str) {
        let p = base.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn manifest(v: &str) -> String {
        format!("\"win32\"\n{{\n\t\"version\"\t\t\"{v}\"\n}}\n")
    }

    const STEAM: &str = r"C:\Program Files (x86)\Steam\steam.exe";
    const S: &str = "drive_c/Program Files (x86)/Steam";

    /// The whole path on a real controller (no engine, no dialog: the verdicts are fed in): the
    /// working client is cloned once, its update breaks it, the rollback puts the client back
    /// with the games, saves and sign-in kept, Steam is pinned, and status shows it.
    #[test]
    fn a_broken_steam_update_rolls_back_and_keeps_the_games() {
        let (rt, id, dir, _root) = super::super::tests::test_runtime("sguard");
        let meta = rt.meta(&id).unwrap();
        put(&dir, &format!("{S}/steam.exe"), "client v1");
        put(&dir, &format!("{S}/steamclient.dll"), "client v1");
        put(&dir, &format!("{S}/bin/cef/x.dll"), "cef");
        put(
            &dir,
            &format!("{S}/package/steam_client_win32.manifest"),
            &manifest("100"),
        );
        put(
            &dir,
            &format!("{S}/steamapps/common/Spacewar/sw.exe"),
            "game",
        );
        put(&dir, &format!("{S}/userdata/1/save.dat"), "save 1");
        let (spec, root) = store::identify(STEAM).unwrap();
        // switch off: nothing at all
        assert!(
            rt.sg_at_start(&id, &meta, STEAM, Mode::Off)
                .unwrap()
                .is_none()
        );
        assert!(!rt.sg_dir(&id).exists(), "off: no file at all");
        assert!(
            rt.sg_at_start(&id, &meta, r"C:\Games\x.exe", Mode::Ask)
                .unwrap()
                .is_none()
        );
        // a steam.exe without Steam's install layout (the reviewer's Desktop probe) is skipped
        put(&dir, "drive_c/Games/Steam/steam.exe", "stray");
        let v = rt
            .sg_at_start(&id, &meta, r"C:\Games\Steam\steam.exe", Mode::Ask)
            .unwrap()
            .unwrap();
        assert!(v["skipped"].as_str().unwrap().contains("lacks"), "{v}");
        // first guarded start: nothing known to work, no rollback point
        let v = rt
            .sg_at_start(&id, &meta, STEAM, Mode::Ask)
            .unwrap()
            .unwrap();
        assert!(v.get("snapshot").is_none(), "{v}");
        assert_eq!(v["version"], json!("100"));
        rt.sg_verdict(
            &id,
            spec,
            &root,
            &Verdict::Healthy {
                title: "Steam".into(),
                after_s: 6,
            },
        );
        // the next start clones the client (not its games) once
        let v = rt
            .sg_at_start(&id, &meta, STEAM, Mode::Ask)
            .unwrap()
            .unwrap();
        let tag = v["snapshot"]["id"].as_str().unwrap().to_string();
        let point = rt
            .sg_point(&id, Store::Steam, &tag)
            .join("drive_c/Program Files (x86)/Steam");
        assert!(point.join("steam.exe").is_file());
        assert!(!point.join("steamapps").exists());
        let v = rt
            .sg_at_start(&id, &meta, STEAM, Mode::Ask)
            .unwrap()
            .unwrap();
        assert!(v.get("snapshot").is_none(), "{v}");
        // Steam updates itself, the person installs a game and saves; its window stays black
        put(&dir, &format!("{S}/steam.exe"), "client v2");
        put(
            &dir,
            &format!("{S}/package/steam_client_win32.manifest"),
            &manifest("200"),
        );
        put(&dir, &format!("{S}/new_in_v2.dll"), "x");
        put(&dir, &format!("{S}/steamapps/common/Later/l.exe"), "later");
        put(&dir, &format!("{S}/userdata/1/save.dat"), "save 2");
        put(&dir, &format!("{S}/skins/mine/s.res"), "my skin");
        let now =
            vmmate_storeguard::fingerprint::fingerprint(spec, &meta.dir.join("drive_c"), &root);
        let mut st = rt.sg_load(&id, spec, &root).unwrap();
        let held = rt.sg_point_ok(&id, &st);
        let d = guard::on_verdict(
            &mut st,
            Mode::Ask,
            &now,
            &Verdict::Broken(Broken::Blank {
                frame: Frame::ContentBlack,
                title: "Steam".into(),
                for_s: 45,
            }),
            held,
            secs(),
        );
        assert!(matches!(d, Decision::Rollback { auto: false, .. }), "{d:?}");
        rt.sg_save(&id, &st).unwrap();
        // the person clicks Roll back
        let r = rt.store_guard_in(&id, "rollback", None, Mode::Ask).unwrap();
        assert_eq!(r["from"], json!("200"), "{r}");
        let s = dir.join(S);
        assert_eq!(
            std::fs::read_to_string(s.join("steam.exe")).unwrap(),
            "client v1"
        );
        assert!(!s.join("new_in_v2.dll").exists());
        assert_eq!(
            std::fs::read_to_string(s.join("steamapps/common/Later/l.exe")).unwrap(),
            "later"
        );
        assert_eq!(
            std::fs::read_to_string(s.join("userdata/1/save.dat")).unwrap(),
            "save 2"
        );
        assert_eq!(
            std::fs::read_to_string(s.join("steam.cfg")).unwrap(),
            vmmate_storeguard::pin::STEAM_CFG_BODY
        );
        let v = rt.store_guard_in(&id, "status", None, Mode::Ask).unwrap();
        assert_eq!(v["clients"][0]["now"], json!("100"), "{v}");
        assert!(v["clients"][0]["record"]["pin"].is_object(), "{v}");
        // unpin removes only vmmate's file
        let v = rt
            .store_guard_in(&id, "unpin", Some("steam"), Mode::Ask)
            .unwrap();
        assert_eq!(v["unpinned"], json!(true), "{v}");
        assert!(!s.join("steam.cfg").exists());
        assert!(rt.store_guard_in(&id, "explode", None, Mode::Ask).is_err());
        assert!(
            rt.store_guard_in(&id, "rollback", Some("epic"), Mode::Ask)
                .is_err()
        );
        // off: the tool is inert
        assert!(rt.store_guard_in(&id, "status", None, Mode::Off).is_err());
        // the person's skins and an unlisted folder came through the rollback
        assert_eq!(
            std::fs::read_to_string(s.join("skins/mine/s.res")).unwrap(),
            "my skin"
        );
        // a pin left when the switch goes off is removed at the next launch
        let mut st = rt.sg_load(&id, spec, &root).unwrap();
        vmmate_storeguard::pin::pin_steam(&s).unwrap();
        guard::pinned(
            &mut st,
            guard::Pin {
                kind: PinKind::SteamCfg,
                at: 1,
                until: u64::MAX,
                version: "100".into(),
            },
        );
        rt.sg_save(&id, &st).unwrap();
        let v = rt
            .sg_at_start(&id, &meta, r"C:\Games\x.exe", Mode::Off)
            .unwrap()
            .unwrap();
        assert_eq!(v["done"][0]["unpinned"], json!(true), "{v}");
        assert!(!s.join("steam.cfg").exists());
        assert!(rt.sg_load(&id, spec, &root).unwrap().pin.is_none());
        assert!(
            rt.sg_at_start(&id, &meta, STEAM, Mode::Off)
                .unwrap()
                .is_none()
        );
        // an unfinished rollback that cannot finish refuses the client's launch, and its journal
        // stays until the person's entries are back
        use std::os::unix::fs::PermissionsExt as _;
        let mut st = rt.sg_load(&id, spec, &root).unwrap();
        st.journal =
            Some(sg::restore::plan(spec, &dir.join("drive_c"), &root, "gone", "t1").unwrap());
        rt.sg_save(&id, &st).unwrap();
        put(
            &dir,
            "drive_c/Program Files (x86)/.Steam.storeguard-t1/notes.txt",
            "mine",
        );
        std::fs::write(s.join(".vmmate-storeguard-restore"), "t1").unwrap();
        std::fs::set_permissions(&s, std::fs::Permissions::from_mode(0o555)).unwrap();
        let e = rt.sg_at_start(&id, &meta, STEAM, Mode::Ask).unwrap_err();
        std::fs::set_permissions(&s, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(e, Error::Busy(_)), "{e}");
        assert!(rt.sg_load(&id, spec, &root).unwrap().journal.is_some());
        let ok = rt
            .sg_at_start(&id, &meta, STEAM, Mode::Ask)
            .unwrap()
            .unwrap();
        assert_eq!(ok["finished_rollback"][0]["store"], json!("steam"), "{ok}");
        // a record that cannot be read may hold a journal: every launch here is refused while
        // the switch is on, a non-client one too, and the record is kept
        let rec = rt.sg_dir(&id).join("steam.json");
        let good = std::fs::read(&rec).unwrap();
        std::fs::write(&rec, b"{").unwrap();
        for exe in [STEAM, r"C:\Games\x.exe"] {
            let e = rt.sg_at_start(&id, &meta, exe, Mode::Ask).unwrap_err();
            assert!(matches!(e, Error::Busy(_)), "{e}");
        }
        assert_eq!(std::fs::read(&rec).unwrap(), b"{");
        std::fs::write(&rec, good).unwrap();
        assert!(
            rt.sg_at_start(&id, &meta, r"C:\Games\x.exe", Mode::Ask)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            std::fs::read_to_string(s.join("notes.txt")).unwrap(),
            "mine"
        );
        assert!(rt.sg_load(&id, spec, &root).unwrap().journal.is_none());
    }
}
