//! Environment snapshots (release-v1 R3, resilience-setup): an APFS clone of a stopped
//! environment's prefix, taken before something may break it (a runtime install, an app's own
//! update, an import), and put back in place on request or when that install fails.
//!
//! - `<home>/snapshots/<env>/<snapshot id>/prefix` is a `clonefile(2)` of the environment
//!   directory (copy-on-write: a 4 GB prefix costs only the blocks changed after it), next to
//!   `snapshot.json` (`created`, `reason`, `base`). At most [`KEEP`] of each kind (vmmate's own before an install, `auto`; the ones taken by a person or an agent) per environment, [`MAX_TOTAL`] in all: the oldest of that kind
//!   goes when a new one is taken.
//! - The environment is stopped first (its registry is on disk then). Taking and restoring both
//!   hold the environment's lock, as `env_reset` does.
//! - Restore clones the snapshot to a new sibling of the environment directory, swaps it in with
//!   an atomic swap (renamex_np RENAME_SWAP) and discards the old one
//!   like a reset (wineserver directory, shader caches and the x86 code cache secret go too, so
//!   nothing translated after the snapshot is reused). The snapshot itself is kept.
//! - `env_destroy` removes the environment's snapshots.
//!
//! - Rollback before change (R2, `VMMATE_AUTO_SNAPSHOT`, `engine` on by default): a launch (or a run of an
//!   installer) first takes an automatic snapshot when an installer is about to run, when the engine
//!   build changed since the environment's previous start, or when the environment changed since a
//!   snapshot over a day old ([`Runtime::auto_snapshot_at_start`]). `app_rollback` (and `vmmate apps
//!   rollback`) restores the newest one taken before a change. docs/designs/no-bottles.md, "Rollback
//!   before change".
//!
//! Prior art: CrossOver has no per-bottle rollback (only "archive bottle", a full tar copy);
//! Whisky none; Windows System Restore snapshots the system volume with VSS. APFS clones give
//! the same rollback in milliseconds and no space until the prefix changes.

use super::*;

/// Snapshots kept per environment.
pub(crate) const KEEP: usize = 3;
const SNAP_DIR: &str = "snapshots";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(from = "SnapMetaFile")]
pub(crate) struct SnapMeta {
    pub id: String,
    pub env: String,
    /// Unix seconds.
    pub created: u64,
    /// The environment's take order: one more than the highest of its snapshots when taken, so
    /// two taken in the same second keep their order ([`Runtime::snapshot_list`]). 0: written
    /// before it existed.
    pub seq: u64,
    pub reason: String,
    pub base: String,
    /// Taken by vmmate before an install (its rollback point), not by the person or an agent.
    pub auto: bool,
    /// What made vmmate take it (R2): `installer`, `engine` or `changed`; none for one taken
    /// before a runtime install (`install_dependency`) or by the person or an agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
}

impl SnapMeta {
    /// vmmate's own snapshot taken right before something changed the environment (an installer,
    /// an engine change, a runtime install): what `app_rollback` goes back to. The periodic
    /// `changed` ones and the copies kept by a manual undo are not.
    pub(crate) fn pre_change(&self) -> bool {
        self.auto && self.trigger.as_deref() != Some(TRIGGER_CHANGED) && !self.undo_copy()
    }

    /// The state a manual undo replaced ([`Runtime::env_undo`]).
    fn undo_copy(&self) -> bool {
        self.auto && self.trigger.as_deref() == Some(TRIGGER_UNDO)
    }
}

/// `snapshot.json` as read: one written before `auto` existed is vmmate's own when its reason
/// is the "before ..." vmmate gives its rollback points.
#[derive(Deserialize)]
struct SnapMetaFile {
    id: String,
    env: String,
    created: u64,
    #[serde(default)]
    seq: u64,
    reason: String,
    base: String,
    #[serde(default)]
    auto: Option<bool>,
    #[serde(default)]
    trigger: Option<String>,
}

impl From<SnapMetaFile> for SnapMeta {
    fn from(f: SnapMetaFile) -> Self {
        let auto = f.auto.unwrap_or_else(|| f.reason.starts_with("before "));
        SnapMeta {
            id: f.id,
            env: f.env,
            created: f.created,
            seq: f.seq,
            reason: f.reason,
            base: f.base,
            auto,
            trigger: f.trigger,
        }
    }
}

/// At most this many snapshots across all environments. A clone shares its blocks with the
/// environment only until either changes, so its real size is not known without walking it;
/// the count bounds what a long-lived set can pin (free space itself is checked by
/// `ensure_space` before each one). A take that would go over it is refused (an install then
/// goes on without its rollback point and says so).
pub(crate) const MAX_TOTAL: usize = 60;

fn valid_snap_id(s: &str) -> bool {
    s.len() == 16 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// A snapshot (or an environment's snapshots folder) being removed is first renamed to
/// `.deleting-<name>-<tag>`: one atomic step takes it out of the list, so a removal cut
/// short (crash, power loss) never leaves a `snapshot.json` beside a half-deleted `prefix/` that
/// the list and `rollback --to` would restore. Leftovers are swept by the next take.
const DELETING: &str = ".deleting-";

/// Remove `dir` (a snapshot or an environment's snapshots folder) as [`DELETING`] says. False:
/// the rename failed and `dir` is still in place (then it is not reported pruned).
fn discard_snapshot_dir(dir: &Path) -> bool {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return false;
    };
    let aside = parent.join(format!("{DELETING}{}-{}", name.to_string_lossy(), new_id()));
    if std::fs::rename(dir, &aside).is_err() {
        return false;
    }
    let _ = std::fs::remove_dir_all(&aside);
    true
}

/// Remove the [`DELETING`] leftovers in `dir` (folders only, never through a link).
fn sweep_deleting(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        if e.file_name().to_string_lossy().starts_with(DELETING)
            && e.file_type().is_ok_and(|t| t.is_dir())
        {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

impl Runtime {
    pub(crate) fn snapshots_root(&self, id: &str) -> PathBuf {
        self.home.join(SNAP_DIR).join(id)
    }

    /// The environment's snapshots, newest first: by take order (`seq`), then, among ones written
    /// before it existed (all older than any with one), by `created` and then `id`. Never by the
    /// clock alone: `created` is whole seconds, and two snapshots of one second in a random order
    /// let the rotation prune the newer one. Entries that are not a snapshot this
    /// controller wrote (no or a bad `snapshot.json`, a link) are left out.
    pub(crate) fn snapshot_list(&self, id: &str) -> Result<Vec<SnapMeta>> {
        Self::validate_id(id)?;
        let root = self.snapshots_root(id);
        let rd = match std::fs::read_dir(&root) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(Error::io("read snapshots", e)),
        };
        let mut out = vec![];
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !valid_snap_id(&name) || !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let m = std::fs::read(e.path().join("snapshot.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<SnapMeta>(&b).ok());
            if let Some(m) = m.filter(|m| m.id == name && m.env == id) {
                out.push(m);
            }
        }
        out.sort_by(|a, b| {
            b.seq
                .cmp(&a.seq)
                .then(b.created.cmp(&a.created))
                .then(b.id.cmp(&a.id))
        });
        Ok(out)
    }

    /// Snapshots across every environment.
    fn snapshot_total(&self) -> usize {
        let Ok(rd) = std::fs::read_dir(self.home.join(SNAP_DIR)) else {
            return 0;
        };
        rd.flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter_map(|n| self.snapshot_list(&n).ok())
            .map(|l| l.len())
            .sum()
    }

    /// `env_snapshots`: the environment's snapshots, newest first.
    pub fn env_snapshots(&self, id: &str) -> Result<Value> {
        self.meta(id)?;
        let list = self.snapshot_list(id)?;
        Ok(json!({"env": id, "snapshots": list, "keep": KEEP}))
    }

    /// `env_snapshot`: stop the environment and clone its directory into a new snapshot.
    pub fn env_snapshot(&self, id: &str, reason: &str) -> Result<Value> {
        self.env_snapshot_kind(id, reason, false)
    }

    /// [`Self::env_snapshot`]; `auto` marks vmmate's own rollback point before an install, which
    /// is kept and pruned apart from the ones the person or an agent took (whatever their label).
    pub(crate) fn env_snapshot_kind(&self, id: &str, reason: &str, auto: bool) -> Result<Value> {
        self.snapshot_take(id, reason, auto, None)
    }

    /// [`Self::env_snapshot_kind`] with the trigger an automatic one records (R2).
    fn snapshot_take(
        &self,
        id: &str,
        reason: &str,
        auto: bool,
        trigger: Option<&str>,
    ) -> Result<Value> {
        self.snapshot_take_keeping(id, reason, auto, trigger, None, |_| Ok(()))
    }

    /// [`Self::snapshot_take`] that never rotates out `keep` (the snapshot an undo goes to).
    /// `prepare` works on the new clone before the snapshot is listed.
    fn snapshot_take_keeping(
        &self,
        id: &str,
        reason: &str,
        auto: bool,
        trigger: Option<&str>,
        keep: Option<&str>,
        prepare: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<Value> {
        let meta = self.meta(id)?;
        let reason: String = reason
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect();
        self.lock_env(id)?;
        self.ensure_space()?;
        let t0 = Instant::now();
        self.warm_end_id(id, "snapshot");
        self.discard_processes(&meta.dir);
        self.stop_env(id, &meta.dir)?;
        let stop_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let root = self.snapshots_root(id);
        std::fs::create_dir_all(&root).map_err(|e| Error::io("create snapshots dir", e))?;
        let _ = std::fs::set_permissions(
            self.home.join(SNAP_DIR),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        );
        crate::env::no_symlinks_in_parents(&self.home, &root)?;
        // a removal cut short (here, or of a whole environment's snapshots) is swept too
        sweep_deleting(&root);
        sweep_deleting(&self.home.join(SNAP_DIR));
        // a snapshot cut short (crash, power loss) has no snapshot.json: swept (under the lock)
        let all = self.snapshot_list(id)?;
        let seq = all.iter().map(|s| s.seq).max().unwrap_or(0) + 1;
        let listed: Vec<String> = all.into_iter().map(|s| s.id).collect();
        if let Ok(rd) = std::fs::read_dir(&root) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if valid_snap_id(&n)
                    && !listed.contains(&n)
                    && e.file_type().is_ok_and(|t| t.is_dir())
                {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        let same_kind = self
            .snapshot_list(id)?
            .iter()
            .filter(|s| s.auto == auto)
            .count();
        // (engine and undo ones are at most KEEP per environment and gone after 7 days)
        if !matches!(trigger, Some(TRIGGER_ENGINE | TRIGGER_UNDO))
            && same_kind < KEEP
            && self.snapshot_total() >= MAX_TOTAL
        {
            return Err(Error::DiskQuota(format!(
                "{MAX_TOTAL} environment snapshots already; env_destroy (or env_reset and a new \
                 snapshot) frees them"
            )));
        }
        let snap = new_id();
        let dir = root.join(&snap);
        std::fs::create_dir(&dir).map_err(|e| Error::io("create snapshot dir", e))?;
        let t1 = Instant::now();
        let prefix = dir.join("prefix");
        if let Err(e) = crate::env::clone_tree(&meta.dir, &prefix).and_then(|_| prepare(&prefix)) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        let clone_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let created = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let m = SnapMeta {
            id: snap.clone(),
            env: id.to_string(),
            created,
            seq,
            reason,
            base: meta.base.clone(),
            auto,
            trigger: trigger.map(str::to_string),
        };
        let bytes =
            serde_json::to_vec_pretty(&m).map_err(|e| Error::io("serialize snapshot", e.into()))?;
        if let Err(e) = write_durable(&dir.join("snapshot.json"), &bytes) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        // keep the newest KEEP (this one among them) of its kind: the automatic ones taken before
        // an install ("before <app>") never push out one the person took. Among the automatic
        // ones the newest taken before a change stays too, however many periodic `changed` ones
        // came after it (snapper's "important" snapshots).
        let same: Vec<SnapMeta> = self
            .snapshot_list(id)?
            .into_iter()
            .filter(|s| s.auto == m.auto && s.undo_copy() == m.undo_copy())
            .collect();
        // The oldest automatic one taken before a change is kept apart too (KEEP counts only the
        // newer ones): the state before the first installer survives however many false
        // positives (a setup tool opened again and again) come after it. Only while
        // VMMATE_AUTO_SNAPSHOT turns `installer` or `changed` on (whose false positives it guards
        // against: engine and runtime-install snapshots have none and rotate normally), and for at
        // most PIN_MAX_AGE_S (its clone drifts toward a full copy).
        let now = unix_secs();
        let oldest_pre = same
            .iter()
            .rev()
            .find(|s| s.pre_change())
            .filter(|s| auto_switch_on() && age(now, s.created) < PIN_MAX_AGE_S)
            .map(|s| s.id.clone());
        let rest: Vec<&SnapMeta> = same
            .iter()
            .filter(|s| Some(&s.id) != oldest_pre.as_ref())
            .collect();
        let mut kept: Vec<String> = vec![];
        if Some(&m.id) != oldest_pre.as_ref() {
            kept.push(m.id.clone());
        }
        if let Some(p) = rest.iter().find(|s| s.pre_change())
            && !kept.contains(&p.id)
        {
            kept.push(p.id.clone());
        }
        for s in &rest {
            if kept.len() >= KEEP {
                break;
            }
            if !kept.contains(&s.id) {
                kept.push(s.id.clone());
            }
        }
        kept.extend(oldest_pre);
        // never prune the rollback snapshot named by an active update.json
        if let Some(um) = self.update_mark(id)
            && !um.snapshot.is_empty()
            && !kept.contains(&um.snapshot)
        {
            kept.push(um.snapshot);
        }
        kept.extend(keep.map(str::to_string));
        // the first undo's copy holds the person's work, later ones often only a snapshot started
        // again: it stays until it expires
        if m.undo_copy() {
            kept.extend(same.last().map(|s| s.id.clone()));
        }
        let pruned: Vec<String> = same
            .into_iter()
            .map(|s| s.id)
            .filter(|s| !kept.contains(s) && discard_snapshot_dir(&root.join(s)))
            .collect();
        Ok(json!({"env": id, "snapshot": m, "pruned": pruned,
            "timings_ms": {"stop": stop_ms, "clone": clone_ms}}))
    }

    /// A manual undo (`env_restore` and `app_rollback` of a person or an agent): the state it
    /// replaces is kept first as a snapshot of its own (`kept_copy`, a clone; gone after 7 days),
    /// then [`Self::env_restore`]. Without that copy (no space; the Steam sign-in environment,
    /// whose login is never copied) the undo goes on and `kept_copy_error` says why.
    pub fn env_undo(&self, id: &str, snap: &str) -> Result<Value> {
        let known = self.snapshot_list(id)?.into_iter().find(|s| s.id == snap);
        let Some(target) = known else {
            return self.env_restore(id, snap); // its error names what is wrong
        };
        let copy = if crate::steamlogin::designated(&self.home).as_deref() == Some(id) {
            Err("the Steam sign-in environment is never copied (it holds the Steam login)".into())
        } else {
            self.undo_copy_take(id, &target).map_err(|e| e.to_string())
        };
        let mut v = self.env_restore(id, snap)?;
        match copy {
            Ok(c) => v["kept_copy"] = c,
            Err(e) => v["kept_copy_error"] = json!(e),
        }
        Ok(v)
    }

    fn undo_copy_take(&self, id: &str, target: &SnapMeta) -> Result<Value> {
        let reason = format!("before going back to {}", local_time(target.created));
        let mark = self.update_mark(id).filter(|m| m.booting);
        let v = self.snapshot_take_keeping(
            id,
            &reason,
            true,
            Some(TRIGGER_UNDO),
            Some(target.id.as_str()),
            |copy| {
                // the copy of a half-done Windows update must not look finished once it is back
                let Some(mark) = mark else {
                    return Ok(());
                };
                let before = self.snapshots_root(id).join(&mark.snapshot).join("prefix");
                if let Some(lib) = self.engine_pe_lib()
                    && valid_snap_id(&mark.snapshot)
                    && before.is_dir()
                    && let Err(e) = crate::baserefresh::mend_wine_files(
                        Some(&before),
                        copy,
                        &prefix_arch(copy),
                        &lib,
                    )
                {
                    eprintln!("vmmate: environment {id}: its kept copy was not mended: {e}");
                }
                crate::env::safe_remove_under(copy, ".update-timestamp").map(|_| ())
            },
        )?;
        Ok(v["snapshot"].clone())
    }

    /// `env_restore`: put a snapshot back as the environment's directory (the snapshot stays).
    pub fn env_restore(&self, id: &str, snap: &str) -> Result<Value> {
        self.meta(id)?;
        self.lock_env(id)?;
        // Take the mark away before the swap (writing it back if restore_snapshot fails): a crash
        // between the swap and the removal would otherwise let the next start put the pre-update
        // snapshot over the one the person chose.
        let prev_mark = self.update_mark(id);
        if prev_mark.is_some() {
            self.clear_update_mark(id);
        }
        let v = match self.restore_snapshot(id, snap) {
            Ok(v) => v,
            Err(e) => {
                if let Some(m) = prev_mark
                    && let Err(we) = self.write_update_mark(id, &m)
                {
                    eprintln!("vmmate: environment {id}: could not restore update.json: {we}");
                }
                return Err(e);
            }
        };
        // The environment is what it was before some change, so its next start on a newer engine
        // takes a new rollback point and update mark.
        if self
            .auto_record(id)
            .is_some_and(|r| r.engine_snapped != [0, 0])
        {
            let _ = self.update_auto_record(id, |r| {
                r.engine_snapped = [0, 0];
            });
        }
        Ok(v)
    }

    /// Put snapshot `snap` back as environment `id`'s directory without touching the update mark
    /// or `auto.json` (used by `env_restore` and by `update_recover`).
    fn restore_snapshot(&self, id: &str, snap: &str) -> Result<Value> {
        let meta = self.meta(id)?;
        if !valid_snap_id(snap) {
            return Err(Error::InvalidArgument(format!("bad snapshot id {snap:?}")));
        }
        let src = self.snapshots_root(id).join(snap);
        let known = self.snapshot_list(id)?.into_iter().find(|s| s.id == snap);
        let Some(sm) = known else {
            return Err(Error::NotFound(format!(
                "snapshot {snap} of environment {id} (env_snapshots lists them)"
            )));
        };
        let prefix = src.join("prefix");
        if !std::fs::symlink_metadata(&prefix).is_ok_and(|m| m.is_dir()) {
            return Err(Error::NotFound(format!("snapshot {snap}: no prefix")));
        }
        let (Some(parent), Some(name)) = (meta.dir.parent(), meta.dir.file_name()) else {
            return Err(Error::InvalidArgument(
                "environment directory has no parent".into(),
            ));
        };
        self.lock_env(id)?;
        self.ensure_space()?;
        let t0 = Instant::now();
        self.warm_end_id(id, "restore");
        self.discard_processes(&meta.dir);
        self.stop_env(id, &meta.dir)?;
        crate::egress::stop_broker(&self.egress_dir(id), Duration::ZERO);
        crate::filedialogs::stop(&self.home, id);
        // a restore cut short (crash, power loss) leaves only its own `<name>.restore-*` clone
        // behind (the swap below is atomic: the environment directory always exists); sweep them
        let stray = format!("{}.restore-", name.to_string_lossy());
        if let Ok(rd) = std::fs::read_dir(parent) {
            for e in rd.flatten() {
                let n = e.file_name();
                let n = n.to_string_lossy();
                if n.starts_with(&stray)
                    && valid_snap_id(&n[stray.len()..])
                    && e.file_type().is_ok_and(|t| t.is_dir())
                {
                    let _ = self.discard_env_dir(&e.path(), true);
                }
            }
        }
        let tag = new_id();
        let mut incoming = name.to_os_string();
        incoming.push(format!(".restore-{tag}"));
        let incoming = parent.join(incoming);
        crate::env::clone_tree(&prefix, &incoming)?;
        // one atomic swap (renamex_np RENAME_SWAP): `incoming` then holds the old environment
        let c = |p: &std::path::Path| {
            std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(p.as_os_str()))
                .map_err(|_| Error::InvalidArgument(format!("{} has a NUL", p.display())))
        };
        let (ci, cd) = (c(&incoming)?, c(&meta.dir)?);
        if let Err(e) = swap_dirs(&ci, &cd) {
            let _ = std::fs::remove_dir_all(&incoming);
            return Err(Error::io(
                "swap the snapshot in (the environment is unchanged)",
                e,
            ));
        }
        let aside = incoming;
        // what ran after the snapshot leaves no cache behind (as env_reset)
        crate::policy::remove_x86_tc_secret(&self.home, &meta.dir);
        lk(&self.shader_tracks).remove(id);
        let _ =
            std::fs::remove_dir_all(crate::shadercache::Scope::Env(id.to_string()).dir(&self.home));
        #[cfg(test)]
        run_before_restore_policy(id);
        with_env_net_lock(&self.home, id, || {
            let cur = self.meta(id)?;
            if cur.egress.as_deref() == Some("internet") {
                self.write_net_policy(&cur)?;
            }
            Ok(())
        })?;
        let discarded = self.discard_env_dir(&aside, true).is_ok();
        Ok(
            json!({"env": id, "restored": sm, "old_discarded": discarded,
            "timings_ms": {"restore": t0.elapsed().as_secs_f64() * 1000.0}}),
        )
    }

    /// The environment's snapshots go with it (`env_destroy`).
    pub(crate) fn forget_snapshots(&self, id: &str) {
        if Self::validate_id(id).is_ok() {
            let _ = discard_snapshot_dir(&self.snapshots_root(id));
        }
    }
}

/// `renamex_np(RENAME_SWAP)`: one atomic swap of two directories.
pub(super) fn swap_dirs(a: &std::ffi::CStr, b: &std::ffi::CStr) -> std::io::Result<()> {
    #[cfg(test)]
    if tests::FAIL_SWAP.with(std::cell::Cell::get) {
        return Err(std::io::Error::from_raw_os_error(libc::EXDEV));
    }
    // SAFETY: two valid NUL-terminated paths; renamex_np does not keep them.
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

// ---- Rollback before change (R2) ----------------------------------------------------------------

/// `VMMATE_AUTO_SNAPSHOT`: unset turns `engine` on alone (a rollback point before an engine
/// update); `1` turns every trigger on, a comma list (`installer,engine`) only those named;
/// empty or `0`: all off (no snapshot, results unchanged).
pub(crate) const AUTO_SWITCH: &str = "VMMATE_AUTO_SNAPSHOT";
pub(crate) const TRIGGER_INSTALLER: &str = "installer";
pub(crate) const TRIGGER_ENGINE: &str = "engine";
pub(crate) const TRIGGER_CHANGED: &str = "changed";
/// The state before a manual undo: kept, rotated and expired apart from the rollback points.
pub(crate) const TRIGGER_UNDO: &str = "undo";
/// `changed`: the newest snapshot must be at least this old (Windows System Restore's default
/// frequency), and the environment is walked at most this often.
pub(crate) const CHANGED_AGE_S: u64 = 24 * 3600;
/// `changed`: environments with more entries are not snapshotted at a launch (a clone's cost
/// grows with its entries); the result says so.
pub(crate) const CHANGED_FILES_MAX: usize = 100_000;
/// `<home>/snapshots/<env>/auto.json`: what the triggers last saw (not a snapshot: no hex name).
const AUTO_RECORD: &str = "auto.json";
/// `auto.json`'s lock file, beside it.
const AUTO_LOCK: &str = ".auto.lock";
/// A `auto.json.<tag>` write file this old is a write cut short: swept.
const AUTO_TMP_STALE_S: u64 = 3600;
/// Bytes of an exe read for its installer marks (as `vmmate apps install`), when installer intel
/// is off.
const INSTALLER_SCAN: u64 = 8 << 20;

/// The triggers `VMMATE_AUTO_SNAPSHOT` turns on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AutoTriggers {
    pub installer: bool,
    pub engine: bool,
    pub changed: bool,
}

impl AutoTriggers {
    pub(crate) fn parse(v: Option<&str>) -> Self {
        match v.map(str::trim).unwrap_or("") {
            "" | "0" => Self::default(),
            "1" => Self {
                installer: true,
                engine: true,
                changed: true,
            },
            list => {
                let mut t = Self::default();
                for w in list.split(',').map(|w| w.trim().to_ascii_lowercase()) {
                    match w.as_str() {
                        TRIGGER_INSTALLER => t.installer = true,
                        TRIGGER_ENGINE => t.engine = true,
                        TRIGGER_CHANGED => t.changed = true,
                        _ => {}
                    }
                }
                t
            }
        }
    }

    /// Resolve `VMMATE_AUTO_SNAPSHOT`: unset turns only `engine` on (every environment gets a
    /// rollback point before an engine update); an explicit value is parsed by [`Self::parse`]
    /// (`"0"` and `""` turn everything off).
    pub(crate) fn from_value(v: Option<&str>) -> Self {
        match v {
            None => Self {
                engine: true,
                ..Self::default()
            },
            Some(s) => Self::parse(Some(s)),
        }
    }

    pub(crate) fn from_env() -> Self {
        Self::from_value(std::env::var(AUTO_SWITCH).ok().as_deref())
    }

    pub(crate) fn any(self) -> bool {
        self.installer || self.engine || self.changed
    }
}

/// Where a start comes from: a launch (every trigger), or a run (`installer` and `engine`; the
/// snapshot upgrades its ordered MCP pass with [`crate::gate::exclusive_section`]); `joined`:
/// next to a live app, which a snapshot would stop, so none is taken (the result says so).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartSite {
    Launch,
    Run { joined: bool },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AutoRecord {
    /// The engine BUILD at the environment's last start, any start (0: unknown).
    #[serde(default)]
    engine_build: u64,
    /// Unix seconds of the last `changed` walk.
    #[serde(default)]
    checked: u64,
    #[serde(default)]
    files: Option<u64>,
    /// The mtime (unix seconds) of the engine's wine.inf at the last start (0: unknown).
    #[serde(default)]
    wine_inf: u64,
    /// The engine (BUILD, wine.inf mtime) whose `engine` snapshot was taken: set only after a
    /// snapshot succeeded, so a failed one is tried again while Wine's prefix update is pending.
    #[serde(default)]
    engine_snapped: [u64; 2],
    /// The last installer snapshot's exe as [`installer_key`] (a fixed-size hash: a guest path
    /// of any length keeps the record under the read cap), its file name to show
    /// (at most [`INSTALLER_NAME_MAX`] characters), and when (unix seconds).
    #[serde(default)]
    installer_sha256: String,
    #[serde(default)]
    installer_name: String,
    #[serde(default)]
    installer_at: u64,
    /// Unix seconds when the last separate Windows update (or repair) finished (0: none).
    #[serde(default)]
    update_done: u64,
}

/// Engine-update snapshots expire once `now` is more than this past both their `created` time
/// and `update_done` (unless named by an active `update.json`).
pub(crate) const ENGINE_SNAP_MAX_AGE_S: u64 = 7 * 86_400;

/// What a run next to a live app reports when the engine changed (no snapshot could be taken).
pub(crate) const ENGINE_SKIPPED_ON_RUN: &str = "engine changed on a run, no rollback point";

/// An installer snapshot of the same exe is not taken again within this (6 h).
pub(crate) const INSTALLER_REPEAT_S: u64 = 6 * 3600;

/// The oldest snapshot taken before a change is kept outside the rotation for at most this
/// long (30 days; docs/designs/no-bottles.md, "Rollback before change"). snapper keeps its
/// "important" snapshots by count alone (NUMBER_LIMIT_IMPORTANT 10, none younger than
/// NUMBER_MIN_AGE 1 h removed); an APFS clone's cost grows with time, not count, so the bound
/// here is an age, a third of System Restore's 90-day restore-point lifetime (RPLifeInterval).
pub(crate) const PIN_MAX_AGE_S: u64 = 30 * 86_400;

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Seconds from `at` to `now`; a stamp in the future (the clock went back) counts as expired
/// (u64::MAX), so it never suppresses a trigger or keeps a snapshot.
fn age(now: u64, at: u64) -> u64 {
    now.checked_sub(at).unwrap_or(u64::MAX)
}

/// `VMMATE_AUTO_SNAPSHOT` turns `installer` or `changed` on (or a test's setting): guards the
/// 30-day pin of the oldest pre-change snapshot against their false positives. Engine snapshots
/// (default on) have no false positives and rotate normally.
fn auto_switch_on() -> bool {
    #[cfg(test)]
    if let Some(on) = tests::AUTO_ON.with(std::cell::Cell::get) {
        return on;
    }
    let t = AutoTriggers::from_env();
    t.installer || t.changed
}

/// Drop quiet default-on `auto_snapshot` results when `VMMATE_AUTO_SNAPSHOT` is unset, so the
/// default-on `engine` trigger adds no noise to ordinary starts while keeping taken snapshots,
/// errors and [`ENGINE_SKIPPED_ON_RUN`].
pub(crate) fn auto_report(v: Option<Value>) -> Option<Value> {
    auto_report_for(v, std::env::var_os(AUTO_SWITCH).is_some())
}

fn auto_report_for(v: Option<Value>, env_set: bool) -> Option<Value> {
    if env_set {
        return v;
    }
    let val = v?;
    let empty_triggers = val
        .get("triggers")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let quiet = empty_triggers
        && val.get("error").is_none()
        && val.get("record_error").is_none()
        && val.get("skipped").and_then(Value::as_str) != Some(ENGINE_SKIPPED_ON_RUN);
    (!quiet).then_some(val)
}

/// `<home>/snapshots/<env>/update.json`: durable marker of an armed or in-flight separate
/// Windows update boot, naming the rollback snapshot taken right before it.
const UPDATE_MARK: &str = "update.json";
const MENDED_UPDATE_NOTE: &str =
    "VMMate finished an interrupted update of this app's Windows files. Your files were kept.";
const REPAIRED_UPDATE_NOTE: &str =
    "VMMate repaired this app's Windows files. If something in it doesn't work, tell us.";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UpdateMark {
    #[serde(default)]
    pub engine: [u64; 2],
    #[serde(default)]
    pub snapshot: String,
    #[serde(default)]
    pub boots: u32,
    #[serde(default)]
    pub booting: bool,
    #[serde(default)]
    pub mended: bool,
    #[serde(default)]
    pub repair: bool,
    /// Failed repairs (or ways back) in a row.
    #[serde(default)]
    pub repair_fails: u32,
}

/// `created` of a snapshot as a person reads it: local "2026-12-23 21:55".
fn local_time(secs: u64) -> String {
    let s = crate::recipe::record::local_stamp(secs.saturating_mul(1000));
    match (
        s.get(..4),
        s.get(4..6),
        s.get(6..8),
        s.get(9..11),
        s.get(11..13),
    ) {
        (Some(y), Some(mo), Some(d), Some(h), Some(mi)) => format!("{y}-{mo}-{d} {h}:{mi}"),
        _ => s,
    }
}

/// This program as a shell command: its full path, quoted (`vmmate` is on PATH only once the
/// person has added it).
fn own_command() -> String {
    std::env::current_exe().map_or_else(
        |_| "vmmate".into(),
        |p| format!("'{}'", p.display().to_string().replace('\'', "'\\''")),
    )
}

/// A rollback point in a list to choose from: its id, date, reason and what it undoes.
fn undoes(s: &SnapMeta) -> String {
    let at = local_time(s.created);
    format!(
        "{} of {at} ({}) undoes everything changed since {at}",
        s.id, s.reason
    )
}

/// Pure expiry check for an automatic `engine`-trigger snapshot: expired only when `now` is
/// strictly more than [`ENGINE_SNAP_MAX_AGE_S`] after BOTH `snap.created` and `update_done`,
/// and `snap` is not named by an active `update.json`. Uses `saturating_sub` so a stamp in the
/// future never expires early.
fn engine_snapshot_expired(
    snap: &SnapMeta,
    marked_snap: Option<&str>,
    update_done: u64,
    now: u64,
) -> bool {
    snap.auto
        && matches!(snap.trigger.as_deref(), Some(TRIGGER_ENGINE | TRIGGER_UNDO))
        && marked_snap != Some(snap.id.as_str())
        && now.saturating_sub(snap.created) > ENGINE_SNAP_MAX_AGE_S
        && now.saturating_sub(update_done) > ENGINE_SNAP_MAX_AGE_S
}

/// Wrap a failed separate Windows update boot error with plain-English reassurance while
/// keeping `AppExitedEarly`'s report (adding `report["message"]`) and `HashMismatch`'s variant.
fn format_update_boot_error(attempt: u32, e: Error) -> Error {
    let max = crate::baserefresh::MAX_TRIES;
    let msg = format!(
        "VMMate couldn't finish updating this app's Windows files (try {attempt} of {max}). Nothing is lost. Open it again to try once more. Cause: {e}"
    );
    match e {
        // not the update's failure: their callers act on the kind
        Error::Destroyed(_) | Error::SandboxUnavailable(_) => e,
        Error::AppExitedEarly { code, mut report } => {
            if let Some(o) = report.as_object_mut() {
                o.insert("message".into(), json!(msg));
            }
            Error::AppExitedEarly { code, report }
        }
        Error::HashMismatch(_) => Error::HashMismatch(msg),
        _ => Error::AppUnresponsive(msg),
    }
}

/// The [`Error::Cancelled`] of a stopped update of an environment's Windows files.
const UPDATE_STOPPED: &str = "the update of its Windows files was stopped";

/// Whether `e` is the update of an environment's Windows files stopped or failed: the start it
/// belongs to ends with it (a runtime install before the start included).
pub(crate) fn is_update_failure(e: &Error) -> bool {
    const FILES: &str = "this app's Windows files";
    match e {
        Error::Cancelled(m) => m == UPDATE_STOPPED,
        Error::AppExitedEarly { report, .. } => report["message"]
            .as_str()
            .is_some_and(|m| m.contains(FILES)),
        e => e.to_string().contains(FILES),
    }
}

/// `e` of putting back or repairing an environment's Windows files, in plain words.
fn repair_error(e: Error) -> Error {
    match e {
        Error::Destroyed(_) | Error::SandboxUnavailable(_) => e,
        e if is_update_failure(&e) => e,
        e => Error::AppUnresponsive(format!(
            "VMMate couldn't repair this app's Windows files. Your files are safe. Open it again to try once more. Cause: {e}"
        )),
    }
}

/// Removes an in-flight [`UpdateRun`] from `Runtime::updates` when dropped.
struct UpdateRunGuard<'a> {
    rt: &'a Runtime,
    id: String,
}

impl Drop for UpdateRunGuard<'_> {
    fn drop(&mut self) {
        lk(&self.rt.updates).remove(&self.id);
    }
}

/// Characters of the installer's file name kept in `auto.json`.
const INSTALLER_NAME_MAX: usize = 64;

/// `auto.json`'s key of installer `exe`: the SHA-256 of its trimmed, lowercase `C:\…` path (the
/// path compares case-insensitively, as Windows does).
fn installer_key(exe: &str) -> String {
    crate::util::sha256_hex(exe.trim().to_ascii_lowercase().as_bytes())
}

/// The file name of a `C:\\…` (or host) path, lowercase.
fn file_name_lower(p: &str) -> String {
    p.rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// The program or its arguments name an installer: msiexec, an `.msi`, or "setup"/"install" in
/// the program's name (`vmmate apps install`'s name rule). Cheap: the MCP gate asks it.
pub(crate) fn is_installer_name(exe: &str, args: &[String]) -> bool {
    let name = file_name_lower(exe);
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    stem == "msiexec"
        || name.ends_with(".msi")
        || ["setup", "install"].iter().any(|w| stem.contains(w))
        || args.iter().any(|a| file_name_lower(a).ends_with(".msi"))
}

/// [`is_installer_name`], or the file is an installer ([`installer_answer`] under the switch
/// `VMMATE_INSTALLER_INTEL`). The one place a launch or a run asks whether an installer runs.
/// `env_dir`: the environment's folder, which `host` lies in. A file that cannot be opened or
/// read is not one.
pub(crate) fn is_installer(env_dir: &Path, host: &Path, exe: &str, args: &[String]) -> bool {
    is_installer_name(exe, args)
        || installer_answer(env_dir, host, exe, vmmate_compatdb::intel::enabled()).unwrap_or(false)
}

/// Whether the file at `host` (in environment folder `env_dir`) is an installer. `intel`
/// (`VMMATE_INSTALLER_INTEL=1`): A3's installer intel decides (an installer kind from the file's
/// structure, read within intel's bounded budget; an uninstaller is not one). Otherwise the
/// installer marks of its first [`INSTALLER_SCAN`] bytes do ([`crate::apps::classify`]). The file
/// is opened once by a walk that follows no link in any folder, and its cache key (size, ctime,
/// inode) and its bytes both come from that descriptor. An answer is kept per file
/// version, so an app opened again and again is read once; None (not opened, not read, intel
/// could not read it) is never kept.
fn installer_answer(env_dir: &Path, host: &Path, exe: &str, intel: bool) -> Option<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let f = crate::guestfs::open_file(env_dir, host).ok()?;
    let m = f.metadata().ok()?;
    // ctime, not mtime: a guest can set a file's mtime back after changing it, never its ctime
    let key = (
        host.to_path_buf(),
        m.len(),
        (m.ctime(), m.ctime_nsec()),
        m.ino(),
        intel,
    );
    static SEEN: std::sync::Mutex<Vec<(InstallerKey, bool)>> = std::sync::Mutex::new(Vec::new());
    let seen = || SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, v)) = seen().iter().find(|(k, _)| *k == key) {
        return Some(*v);
    }
    let v = if intel {
        vmmate_compatdb::installer_intel_opened(host, f)
            .ok()?
            .installer
            .is_some_and(|i| i.flavor != Some("uninstaller"))
    } else {
        use std::io::Read as _;
        let mut head = Vec::new();
        f.take(INSTALLER_SCAN).read_to_end(&mut head).ok()?;
        matches!(
            crate::apps::classify(&file_name_lower(exe), &head),
            Ok(crate::apps::Kind::Msi | crate::apps::Kind::Installer)
        )
    };
    let mut s = seen();
    if s.len() >= INSTALLER_SEEN_MAX {
        s.remove(0);
    }
    s.push((key, v));
    Some(v)
}

/// [`installer_answer`]'s cache key: the file's host path, size, ctime and inode, and whether
/// intel decided.
type InstallerKey = (PathBuf, u64, (i64, i64), u64, bool);
/// Files whose [`installer_answer`] is kept (the oldest goes first).
const INSTALLER_SEEN_MAX: usize = 256;

/// What [`tree_scan`] saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Scan {
    /// Entries counted (at most `max` + 1).
    pub entries: usize,
    /// Over `max` entries: the walk stopped there.
    pub capped: bool,
    /// Something modified or changed at or after `since` was seen.
    pub changed: bool,
    /// A folder could not be opened or read (or lies deeper than [`SCAN_DEPTH_MAX`]): what it
    /// holds is not known.
    pub unknown: bool,
}

impl Scan {
    /// Nothing newer, and the walk saw everything.
    #[cfg(test)]
    pub(crate) fn unchanged(self) -> bool {
        !self.changed && !self.unknown && !self.capped
    }
}

/// [`CHANGED_FILES_MAX`], or a test's.
fn scan_max() -> usize {
    #[cfg(test)]
    if let Some(m) = tests::SCAN_MAX.with(std::cell::Cell::get) {
        return m;
    }
    CHANGED_FILES_MAX
}

/// Folders deeper than this below the environment are not walked (counted as unknown).
const SCAN_DEPTH_MAX: usize = 64;

/// Entries below `dir`, counting at most `max` + 1, and whether `dir` or any of them was modified
/// or changed at or after `since` (unix seconds; None: changed). Each folder is opened relative to
/// its parent without following a link (`guestfs`), so a link the guest planted (or swapped in
/// during the walk) never takes it outside the environment. A folder is opened when the walk
/// reaches it: only the chain of its parents is open (at most [`SCAN_DEPTH_MAX`] descriptors),
/// and one that cannot be opened makes the result unknown, never unchanged.
pub(crate) fn tree_scan(dir: &Path, since: Option<u64>, max: usize) -> Scan {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt as _;
    struct Frame {
        fd: std::os::fd::OwnedFd,
        shown: PathBuf,
        names: Vec<std::ffi::CString>,
        next: usize,
    }
    let newer =
        |st: &libc::stat| since.is_none_or(|s| st.st_mtime.max(st.st_ctime) >= s as libc::time_t);
    let mut scan = Scan {
        entries: 0,
        capped: false,
        changed: since.is_none(),
        unknown: false,
    };
    let list = |fd: &std::os::fd::OwnedFd, shown: &Path, scan: &mut Scan| {
        let room = max + 1 - scan.entries.min(max);
        crate::guestfs::list_at_max(fd, shown, room).unwrap_or_else(|_| {
            scan.unknown = true;
            vec![]
        })
    };
    let Ok(top) = crate::guestfs::open_dir(dir, dir) else {
        scan.unknown = true;
        return scan;
    };
    // SAFETY: zeroed stat is a valid out-buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: top is open, st a valid out-buffer.
    if unsafe { libc::fstat(top.as_raw_fd(), &mut st) } == 0 {
        scan.changed |= newer(&st);
    }
    let names = list(&top, dir, &mut scan);
    let mut stack = vec![Frame {
        fd: top,
        shown: dir.to_path_buf(),
        names,
        next: 0,
    }];
    loop {
        let depth = stack.len();
        let Some(f) = stack.last_mut() else {
            break;
        };
        let Some(name) = f.names.get(f.next).cloned() else {
            stack.pop();
            continue;
        };
        f.next += 1;
        scan.entries += 1;
        if scan.entries > max {
            scan.capped = true;
            return scan;
        }
        // SAFETY: zeroed stat is a valid out-buffer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: f.fd open, name NUL-terminated, st a valid out-buffer; AT_SYMLINK_NOFOLLOW:
        // a link is looked at, never through.
        let rc = unsafe {
            libc::fstatat(
                f.fd.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            scan.unknown = true;
            continue;
        }
        scan.changed |= newer(&st);
        if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            continue;
        }
        if depth > SCAN_DEPTH_MAX {
            scan.unknown = true;
            continue;
        }
        let os = std::ffi::OsStr::from_bytes(name.to_bytes());
        let Ok(Some(sub)) = crate::guestfs::open_sub(&f.fd, os, &f.shown) else {
            scan.unknown = true;
            continue;
        };
        let shown = f.shown.join(os);
        let names = list(&sub, &shown, &mut scan);
        stack.push(Frame {
            fd: sub,
            shown,
            names,
            next: 0,
        });
    }
    scan
}

/// Remove `auto.json.<tag>` files in `root` last modified [`AUTO_TMP_STALE_S`] or more before
/// `now` (regular files only; a link is never followed). Called under the record's lock, which
/// every writer holds while its own one exists.
fn sweep_auto_tmps(root: &Path, now: u64) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let prefix = format!("{AUTO_RECORD}.");
    for e in rd.flatten() {
        let name = e.file_name();
        if !name.to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let Ok(m) = std::fs::symlink_metadata(e.path()) else {
            continue;
        };
        let mtime = std::os::unix::fs::MetadataExt::mtime(&m).max(0) as u64;
        if m.is_file() && age(now, mtime) >= AUTO_TMP_STALE_S {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// R2 `engine`: why this start is the first on a new engine, None when it is not. `pending`: Wine
/// will update the prefix on this boot (`.update-timestamp` against the engine's wine.inf; None:
/// the engine has no wine.inf to tell). With it, the snapshot is taken only before the update
/// really runs (a run that booted the new engine already leaves nothing pending), once per engine
/// (`engine_snapped`: a prefix whose update never lands does not take one at every launch).
/// Without it, the BUILD at the previous start (recorded at every start) decides.
fn engine_change(
    rec: Option<&AutoRecord>,
    build: u64,
    inf: u64,
    pending: Option<bool>,
) -> Option<String> {
    let done = rec.is_some_and(|r| r.engine_snapped == [build, inf]);
    let rebuilt = rec
        .filter(|r| r.engine_build != 0 && build != 0 && r.engine_build != build)
        .map(|r| format!("the engine update (build {} to {build})", r.engine_build));
    match pending {
        Some(false) => None,
        Some(true) if done => None,
        Some(true) => Some(rebuilt.unwrap_or_else(|| "the engine's prefix update".to_string())),
        None if done => None,
        None => rebuilt,
    }
}

impl Runtime {
    fn update_mark_path(&self, id: &str) -> PathBuf {
        self.snapshots_root(id).join(UPDATE_MARK)
    }

    pub(crate) fn update_mark(&self, id: &str) -> Option<UpdateMark> {
        use std::io::Read as _;
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.update_mark_path(id))
            .ok()?;
        let mut b = Vec::new();
        f.take(4096).read_to_end(&mut b).ok()?;
        serde_json::from_slice(&b).ok()
    }

    fn write_update_mark(&self, id: &str, mark: &UpdateMark) -> Result<()> {
        let root = self.snapshots_root(id);
        std::fs::create_dir_all(&root).map_err(|e| Error::io("create snapshots dir", e))?;
        let _ = std::fs::set_permissions(
            self.home.join(SNAP_DIR),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        );
        crate::env::no_symlinks_in_parents(&self.home, &root)?;
        let bytes =
            serde_json::to_vec(mark).map_err(|e| Error::io("serialize update.json", e.into()))?;
        write_durable(&self.update_mark_path(id), &bytes)
    }

    pub(crate) fn clear_update_mark(&self, id: &str) {
        let p = self.update_mark_path(id);
        if let Err(e) = std::fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "vmmate: environment {id}: could not remove {}: {e}",
                p.display()
            );
        }
    }

    pub(crate) fn set_update_note(&self, id: &str, note: &str) {
        lk(&self.update_notes).insert(id.to_string(), note.to_string());
    }

    pub(crate) fn take_update_note(&self, id: &str) -> Option<String> {
        lk(&self.update_notes).remove(id)
    }

    fn record_update_done(&self, id: &str) {
        let now = unix_secs();
        if let Err(e) = self.update_auto_record(id, |r| {
            r.update_done = now;
        }) {
            eprintln!("vmmate: environment {id}: could not record update_done in auto.json: {e}");
        }
    }

    /// Discard `id`'s automatic `engine` and `undo` snapshots past [`ENGINE_SNAP_MAX_AGE_S`], once
    /// its program has started: they leave the list here, and a thread deletes their files and
    /// what an earlier removal cut short left (joined when the runtime is dropped).
    pub(crate) fn expire_engine_snapshots(&self, id: &str) {
        let Ok(list) = self.snapshot_list(id) else {
            return;
        };
        let marked = self.update_mark(id).map(|m| m.snapshot);
        let update_done = self.auto_record(id).map_or(0, |r| r.update_done);
        let now = unix_secs();
        let root = self.snapshots_root(id);
        for s in &list {
            if engine_snapshot_expired(s, marked.as_deref(), update_done, now)
                && std::fs::rename(
                    root.join(&s.id),
                    root.join(format!("{DELETING}{}-{}", s.id, new_id())),
                )
                .is_ok()
            {
                eprintln!("vmmate: environment {id}: expired snapshot {}", s.id);
            }
        }
        let leftovers = std::fs::read_dir(&root).is_ok_and(|rd| {
            rd.flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(DELETING))
        });
        if leftovers
            && let Ok(h) = std::thread::Builder::new()
                .name("snap-trash".into())
                .spawn(move || sweep_deleting(&root))
        {
            let mut t = lk(&self.trash);
            t.retain(|h| !h.is_finished());
            t.push(h);
        }
    }

    /// Whether the next cold start of environment `id` will run a Windows prefix update
    /// (read-only, for `profile::explain` and the status bar).
    pub(crate) fn windows_update_due(&self, id: &str) -> bool {
        let Ok(meta) = self.meta(id) else {
            return false;
        };
        if lk(&self.live).contains_key(id) || self.warm_holds(id) || prefix_is_running(&meta.dir) {
            return false;
        }
        self.update_mark(id).is_some() || self.stale_boot_needed(&meta.dir)
    }

    /// Cancel an in-flight separate Windows update boot for `id`: false when none runs.
    /// Sets its cancel flag and kills processes in the prefix every 200 ms (at most 10 s) until
    /// the update exits.
    pub fn update_cancel(&self, id: &str) -> bool {
        match self.update_cancel_begin(id) {
            Some(run) => {
                self.update_cancel_finish(id, &run);
                true
            }
            None => false,
        }
    }

    /// Mark the update that runs in `id` now as cancelled (never a later one): under the map's
    /// lock, so an update that already left the map was not cancelled and one still in it sees it.
    pub(crate) fn update_cancel_begin(&self, id: &str) -> Option<Arc<UpdateRun>> {
        let updates = lk(&self.updates);
        let run = updates.get(id)?;
        run.cancel.store(true, Ordering::SeqCst);
        Some(Arc::clone(run))
    }

    /// Run `f` while an update of `id`'s Windows files is under way (one that ends when it is
    /// cancelled); whether it was cancelled.
    #[cfg(test)]
    pub(crate) fn cancelled_during_update(&self, id: &str, f: impl FnOnce()) -> bool {
        let run = Arc::new(UpdateRun {
            exe: String::new(),
            cancel: AtomicBool::new(false),
            killing: Mutex::default(),
        });
        lk(&self.updates).insert(id.to_string(), Arc::clone(&run));
        let over = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !run.cancel.load(Ordering::SeqCst) && !over.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                lk(&self.updates).remove(id);
            });
            f();
            over.store(true, Ordering::SeqCst);
        });
        run.cancel.load(Ordering::SeqCst)
    }

    /// Kill what `run` runs until it ends (at most 10 s).
    pub(crate) fn update_cancel_finish(&self, id: &str, run: &Arc<UpdateRun>) {
        let dir = self.meta(id).ok().map(|m| m.dir);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            {
                // the update takes this lock once it has left the map: no kill reaches what
                // starts after it
                let _killing = lk(&run.killing);
                if !lk(&self.updates)
                    .get(id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, run))
                {
                    return;
                }
                if let Some(dir) = &dir {
                    self.kill_busy_helpers(dir);
                    self.discard_processes(dir);
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Arm the separate Windows update boot for environment `id` if Wine would run a prefix update
    /// on `dir` now: writes `update.json` naming the rollback snapshot just taken.
    pub(crate) fn update_arm(
        &self,
        id: &str,
        dir: &Path,
        snapshot: &str,
        engine: [u64; 2],
    ) -> Result<()> {
        if !self.stale_boot_needed(dir) {
            return Ok(());
        }
        self.write_update_mark(
            id,
            &UpdateMark {
                engine,
                snapshot: snapshot.to_string(),
                boots: 0,
                booting: false,
                mended: false,
                repair: false,
                repair_fails: 0,
            },
        )
    }

    /// `e` of a repair (or of going back to the snapshot) for the person. Counted in the mark:
    /// from the third in a row on, the text names the snapshot to go back to and the command.
    /// The next start still tries again. Too little space is told as it is and not counted.
    fn repair_failed(&self, id: &str, e: Error) -> Error {
        if matches!(
            e,
            Error::Destroyed(_) | Error::SandboxUnavailable(_) | Error::DiskQuota(_)
        ) {
            return repair_error(e);
        }
        let Some(mut mark) = self.update_mark(id) else {
            return repair_error(e);
        };
        mark.repair_fails = mark.repair_fails.saturating_add(1);
        let max = crate::baserefresh::MAX_TRIES;
        let snapshot = mark.snapshot.clone();
        let fails = mark.repair_fails;
        if let Err(we) = self.write_update_mark(id, &mark) {
            eprintln!("vmmate: environment {id}: could not count the failed repair: {we}");
        }
        if fails < max {
            return repair_error(e);
        }
        let list = self.snapshot_list(id).unwrap_or_default();
        let back = list
            .iter()
            .find(|s| s.id == snapshot)
            .or_else(|| list.iter().find(|s| s.pre_change()));
        let way = match back {
            Some(s) => {
                let app = crate::apps::app_of_env(&self.home, id);
                format!(
                    "To go back to the app as it was on {}, run in Terminal: {} apps rollback {} --to {}",
                    local_time(s.created),
                    own_command(),
                    app.as_deref().unwrap_or("<app id>"),
                    s.id
                )
            }
            None => "No snapshot of it is left to go back to; please tell us".into(),
        };
        Error::AppUnresponsive(format!(
            "VMMate couldn't repair this app's Windows files after {max} tries. Your files are safe. {way}. Cause: {e}"
        ))
    }

    /// Repair an interrupted Windows update when going back to its snapshot was refused (files
    /// outside Windows changed since, or the snapshot is gone): mend truncated or missing Wine
    /// files, clear `.update-timestamp`, take a fresh snapshot and re-arm the update mark.
    /// Caller holds the exclusive section with the environment stopped.
    fn update_repair(
        &self,
        id: &str,
        meta: &EnvMeta,
        mark: &UpdateMark,
        before: Option<&Path>,
        lib: Option<&Path>,
    ) -> Result<()> {
        self.update_space(&meta.dir)?;
        // the cut-short boot ran guest code: no link of its making is in the way of the files
        sanitize(&meta.dir, self.engine.z_drive().as_deref())?;
        if let Some(lib) = lib {
            let arch = prefix_arch(&meta.dir);
            crate::baserefresh::mend_wine_files(before, &meta.dir, &arch, lib)?;
        }
        crate::env::safe_remove_under(&meta.dir, ".update-timestamp")?;
        let v = self.snapshot_take(
            id,
            "before finishing an interrupted Windows update",
            true,
            Some(TRIGGER_ENGINE),
        )?;
        let new_snap = v["snapshot"]["id"].as_str().unwrap_or_default().to_string();
        let (build, _, inf_mtime) = self.engine_now();
        let engine_now = [build, inf_mtime];
        let (boots, repair) = if mark.engine == engine_now {
            (mark.boots, mark.repair)
        } else {
            (0, false)
        };
        self.write_update_mark(
            id,
            &UpdateMark {
                engine: engine_now,
                snapshot: new_snap,
                boots,
                booting: false,
                mended: true,
                repair,
                repair_fails: 0,
            },
        )?;
        if let Err(e) = self.update_auto_record(id, |r| {
            r.engine_snapped = engine_now;
        }) {
            eprintln!("vmmate: environment {id}: could not update auto.json after repair: {e}");
        }
        Ok(())
    }

    /// If a previous separate Windows update boot for environment `id` was cut short (`booting`
    /// still set in `update.json`), put the environment back to its pre-update snapshot so the
    /// upcoming start can try the update again. When going back is refused (files outside Windows
    /// changed since, or the snapshot is gone), mends damaged/missing Wine files in place and
    /// re-arms the update instead of leaving the prefix half-updated.
    pub(crate) fn update_recover(&self, id: &str, meta: &EnvMeta) -> Result<()> {
        let Some(mark) = self.update_mark(id) else {
            return Ok(());
        };
        // A server still running here without a live app or a warm session of ours is the cut-short
        // boot itself (its controller died): the restore/repair below stops it.
        if !mark.booting || lk(&self.live).contains_key(id) || self.warm_holds(id) {
            return Ok(());
        }
        let snap_prefix = if valid_snap_id(&mark.snapshot)
            && self
                .snapshot_list(id)
                .ok()
                .is_some_and(|l| l.iter().any(|s| s.id == mark.snapshot))
        {
            let p = self.snapshots_root(id).join(&mark.snapshot).join("prefix");
            std::fs::symlink_metadata(&p)
                .is_ok_and(|m| m.is_dir())
                .then_some(p)
        } else {
            None
        };
        let lib = self.engine_pe_lib();
        let restored = crate::gate::exclusive_section(|| -> Result<bool> {
            self.warm_end_id(id, "update_recover");
            self.discard_processes(&meta.dir);
            self.stop_env(id, &meta.dir)?;
            let can_restore = match &snap_prefix {
                Some(sp) => {
                    let arch = prefix_arch(sp);
                    crate::baserefresh::update_only_touched_wine(
                        sp,
                        &meta.dir,
                        &arch,
                        lib.as_deref().unwrap_or(Path::new("")),
                    )
                }
                None => false,
            };
            if !can_restore {
                if snap_prefix.is_none() {
                    eprintln!(
                        "vmmate: environment {id}: interrupted Windows update cannot be rolled back (snapshot {} is gone or has no prefix); mending and finishing the update instead",
                        mark.snapshot
                    );
                } else {
                    eprintln!(
                        "vmmate: environment {id}: interrupted Windows update cannot be rolled back because files outside Windows changed since; mending and finishing the update instead"
                    );
                }
                self.update_repair(id, meta, &mark, snap_prefix.as_deref(), lib.as_deref())
                    .map_err(|e| self.repair_failed(id, e))?;
                return Ok(false);
            }
            self.restore_snapshot(id, &mark.snapshot)
                .map_err(|e| self.repair_failed(id, e))?;
            let (build, _, inf_mtime) = self.engine_now();
            let engine_now = [build, inf_mtime];
            let (boots, repair) = if mark.engine == engine_now {
                (mark.boots, mark.repair)
            } else {
                (0, false)
            };
            self.write_update_mark(
                id,
                &UpdateMark {
                    engine: engine_now,
                    snapshot: mark.snapshot,
                    boots,
                    booting: false,
                    mended: mark.mended,
                    repair,
                    repair_fails: 0,
                },
            )?;
            if let Err(e) = self.update_auto_record(id, |r| {
                r.engine_snapped = engine_now;
            }) {
                eprintln!(
                    "vmmate: environment {id}: could not update auto.json after recovery: {e}"
                );
            }
            Ok(true)
        })?;
        if restored {
            eprintln!(
                "vmmate: environment {id}: its Windows update was cut short; put back to the snapshot from before it, trying again"
            );
        }
        Ok(())
    }

    /// Run an armed environment Windows update as its own sandboxed boot before any program's
    /// command is built, so an interrupted update loses no user work and is rolled back by
    /// [`Self::update_recover`] at the next start.
    pub(crate) fn update_boot(&self, id: &str, meta: &EnvMeta, exe: &str) -> Result<()> {
        if !AutoTriggers::from_env().engine {
            if self.update_mark(id).is_some() {
                self.clear_update_mark(id);
            }
            return Ok(());
        }
        let host = self.host_name_of(&meta.dir);
        self.update_boot_for(id, meta, exe, |dir| {
            self.boot_base(dir, Some(&host)).map(|_| ())
        })
    }

    #[cfg(test)]
    fn update_boot_with(
        &self,
        id: &str,
        meta: &EnvMeta,
        boot: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        self.update_boot_for(id, meta, "", boot)
    }

    fn update_boot_for(
        &self,
        id: &str,
        meta: &EnvMeta,
        exe: &str,
        boot: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        let Some(mut mark) = self.update_mark(id) else {
            return Ok(());
        };
        if !self.stale_boot_needed(&meta.dir) {
            self.clear_update_mark(id);
            return Ok(());
        }
        if lk(&self.live).contains_key(id) || self.warm_holds(id) {
            return Ok(());
        }
        let (build, _, inf_mtime) = self.engine_now();
        let engine_now = [build, inf_mtime];
        if mark.engine != engine_now {
            mark.engine = engine_now;
            mark.boots = 0;
            mark.repair = false;
            mark.repair_fails = 0;
            self.write_update_mark(id, &mark)?;
        }
        if mark.repair {
            return self
                .update_repair_only(id, meta, inf_mtime)
                .map_err(|e| self.repair_failed(id, e));
        }
        if mark.boots >= crate::baserefresh::MAX_TRIES {
            let next = UpdateMark {
                repair: true,
                ..mark
            };
            self.write_update_mark(id, &next)?;
            return Err(Error::AppUnresponsive(format!(
                "VMMate couldn't update this app's Windows files after {} tries. Your files are safe. Open it once more to repair it.",
                crate::baserefresh::MAX_TRIES,
            )));
        }
        self.update_space(&meta.dir)?;
        if prefix_is_running(&meta.dir) {
            self.stop_env(id, &meta.dir)?;
        }
        let run = Arc::new(UpdateRun {
            exe: exe.to_string(),
            cancel: AtomicBool::new(false),
            killing: Mutex::default(),
        });
        lk(&self.updates).insert(id.to_string(), Arc::clone(&run));
        let run_guard = UpdateRunGuard {
            rt: self,
            id: id.to_string(),
        };
        let next_mark = UpdateMark {
            boots: mark.boots.saturating_add(1),
            booting: true,
            ..mark.clone()
        };
        self.write_update_mark(id, &next_mark)?;
        let t0 = Instant::now();
        let boot_res = boot(&meta.dir);
        drop(run_guard);
        drop(lk(&run.killing));
        let cancelled = run.cancel.load(Ordering::SeqCst);
        let check_res = boot_res.and_then(|()| {
            // guest code ran: clean links before inspecting or continuing
            sanitize(&meta.dir, self.engine.z_drive().as_deref())?;
            if let Some(inf) = self.engine_wine_inf()
                && base_needs_update(&meta.dir, &inf)
            {
                return Err(Error::AppExitedEarly {
                    code: None,
                    report: json!({
                        "stage": "wineboot --update",
                        "detail": "the boot did not bring .update-timestamp up to this engine's wine.inf",
                    }),
                });
            }
            if let Some(lib) = self.engine_pe_lib()
                && valid_snap_id(&mark.snapshot)
            {
                let snap_prefix = self.snapshots_root(id).join(&mark.snapshot).join("prefix");
                if std::fs::symlink_metadata(&snap_prefix).is_ok_and(|m| m.is_dir()) {
                    let arch = prefix_arch(&meta.dir);
                    let missing = crate::pecopies::lost(&snap_prefix, &meta.dir, &arch, &lib)?;
                    if let Some(first) = missing.first() {
                        return Err(Error::HashMismatch(format!(
                            "the update lost {} system files the engine ships (first: {first})",
                            missing.len(),
                        )));
                    }
                }
            }
            Ok(())
        });
        match check_res {
            Ok(()) if !cancelled => {
                self.clear_update_mark(id);
                self.record_update_done(id);
                if mark.mended {
                    self.set_update_note(id, MENDED_UPDATE_NOTE);
                }
                eprintln!(
                    "vmmate: environment {id}: updated Windows files in {:.1} s",
                    t0.elapsed().as_secs_f64()
                );
                Ok(())
            }
            // also when the boot had ended well: the kill may have cut off Wine's last writes
            _ if cancelled => {
                let uncounted = UpdateMark {
                    boots: mark.boots,
                    booting: true,
                    ..next_mark
                };
                if let Err(we) = self.write_update_mark(id, &uncounted) {
                    eprintln!(
                        "vmmate: environment {id}: could not rewrite update.json after stop: {we}"
                    );
                }
                if let Err(re) = self.update_recover(id, meta) {
                    eprintln!(
                        "vmmate: environment {id}: could not recover after stopped update: {re}"
                    );
                }
                Err(Error::Cancelled(UPDATE_STOPPED.into()))
            }
            Err(e) => Err(format_update_boot_error(next_mark.boots, e)),
            Ok(()) => Ok(()),
        }
    }

    /// Host-only repair after [`crate::baserefresh::MAX_TRIES`] failed update boots: renews every
    /// Wine PE copy atomically without running guest code and writes `.update-timestamp` so Wine
    /// does not start the failing update inside the app's launch.
    fn update_repair_only(&self, id: &str, meta: &EnvMeta, inf_mtime: u64) -> Result<()> {
        self.update_space(&meta.dir)?;
        if prefix_is_running(&meta.dir) {
            self.stop_env(id, &meta.dir)?;
        }
        sanitize(&meta.dir, self.engine.z_drive().as_deref())?;
        if let Some(lib) = self.engine_pe_lib() {
            let pe_id = self.engine_pe_id_of(&lib);
            crate::baserefresh::refresh_env(&meta.dir, &lib, &pe_id)?;
        }
        if inf_mtime != 0 {
            let stamp = format!("{inf_mtime}\r\n");
            crate::guestfs::write_atomic(
                &meta.dir,
                &meta.dir.join(".update-timestamp"),
                stamp.as_bytes(),
                0o644,
            )?;
        }
        self.clear_update_mark(id);
        self.record_update_done(id);
        self.set_update_note(id, REPAIRED_UPDATE_NOTE);
        eprintln!("vmmate: environment {id}: repaired Windows files without running wineboot");
        Ok(())
    }

    fn auto_record_path(&self, id: &str) -> PathBuf {
        self.snapshots_root(id).join(AUTO_RECORD)
    }

    fn auto_record(&self, id: &str) -> Option<AutoRecord> {
        use std::io::Read as _;
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.auto_record_path(id))
            .ok()?;
        let mut b = Vec::new();
        f.take(4096).read_to_end(&mut b).ok()?;
        serde_json::from_slice(&b).ok()
    }

    /// Change environment `id`'s `auto.json` with `f`: read, changed and written by one writer at
    /// a time, in this controller (a mutex) and across processes (`flock` on `.auto.lock` beside
    /// it, opened without following a link), as `profile::update_record`.
    /// Under the lock, `auto.json.<tag>` files over [`AUTO_TMP_STALE_S`] old (a write cut short)
    /// are swept. Nothing is written when `f` changes nothing.
    fn update_auto_record(&self, id: &str, f: impl FnOnce(&mut AutoRecord)) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd as _;
        static WRITERS: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = WRITERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = self.snapshots_root(id);
        std::fs::create_dir_all(&root).map_err(|e| Error::io("create snapshots dir", e))?;
        let _ = std::fs::set_permissions(
            self.home.join(SNAP_DIR),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        );
        crate::env::no_symlinks_in_parents(&self.home, &root)?;
        let lock_path = root.join(AUTO_LOCK);
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
            .map_err(|e| Error::io_path("open", &lock_path, e))?;
        // SAFETY: flock on a descriptor this function owns; released when `lock` closes
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(Error::io_path(
                "lock",
                &lock_path,
                std::io::Error::last_os_error(),
            ));
        }
        sweep_auto_tmps(&root, unix_secs());
        let cur = self.auto_record(id);
        let mut next = cur.clone().unwrap_or_default();
        f(&mut next);
        if cur.as_ref() == Some(&next) {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&next).map_err(|e| Error::io("serialize", e.into()))?;
        let tmp = root.join(format!("{AUTO_RECORD}.{}", new_id()));
        std::fs::write(&tmp, bytes).map_err(|e| Error::io("write auto.json", e))?;
        std::fs::rename(&tmp, self.auto_record_path(id)).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Error::io("rename auto.json", e)
        })
    }

    /// The engine now: its BUILD and its wine.inf (with the file's mtime, 0 when unknown).
    fn engine_now(&self) -> (u64, Option<PathBuf>, u64) {
        let build = crate::profile::engine_build(self.engine_install_root());
        let inf = self.engine_wine_inf();
        let mtime = inf
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| {
                std::os::unix::fs::MetadataExt::mtime(&m).max(0) as u64
            });
        (build, inf, mtime)
    }

    /// The `engine` snapshot environment `id` (its folder `dir`) still owes before it boots
    /// ([`engine_change`]): why, and the engine (BUILD, wine.inf mtime) it is for. None when the
    /// `engine` trigger is off or nothing is owed.
    pub(crate) fn engine_owed(
        &self,
        id: &str,
        dir: &Path,
        on: AutoTriggers,
    ) -> Option<(String, [u64; 2])> {
        if !on.engine {
            return None;
        }
        let (build, inf, inf_mtime) = self.engine_now();
        let pending = inf.map(|inf| base_needs_update(dir, &inf));
        engine_change(self.auto_record(id).as_ref(), build, inf_mtime, pending)
            .map(|w| (w, [build, inf_mtime]))
    }

    /// `install_dependency` took its own snapshot before running installer `exe` (a C:\\ path): in
    /// one `auto.json` update it is that installer's snapshot (as the `installer` trigger records
    /// one, so a run of it within [`INSTALLER_REPEAT_S`] takes none) and, with `engine`
    /// ([`Self::engine_owed`]), the new engine's rollback point.
    pub(crate) fn auto_install_snapped(
        &self,
        id: &str,
        exe: &str,
        engine: Option<[u64; 2]>,
    ) -> Result<()> {
        let now = unix_secs();
        self.update_auto_record(id, |r| {
            if let Some(e) = engine {
                r.engine_snapped = e;
            }
            r.installer_sha256 = installer_key(exe);
            r.installer_name = file_name_lower(exe)
                .chars()
                .take(INSTALLER_NAME_MAX)
                .collect();
            r.installer_at = now;
        })
    }

    /// R2: every start of environment `id` (folder `dir`; launch, run, a warm session's or a
    /// pre-boot's, a runtime install's: all build their command with `run_command`) records the
    /// engine it boots, so the `engine` trigger compares with the last boot, not with the last
    /// launch. Only while the `engine` trigger is on, and never while that engine's snapshot is
    /// still owed (it failed, or the start could not take one): the new BUILD is recorded only
    /// with a rollback point, and the next start that can take one does (R3).
    pub(crate) fn auto_note_start(&self, id: &str, dir: &Path, on: AutoTriggers) {
        if !on.engine || self.engine_owed(id, dir, on).is_some() {
            return;
        }
        let (build, _, inf) = self.engine_now();
        let note = |r: &mut AutoRecord| {
            if build != 0 {
                r.engine_build = build;
            }
            if inf != 0 {
                r.wine_inf = inf;
            }
        };
        // the common case (nothing new) reads only, without the lock
        let rec = self.auto_record(id);
        let mut next = rec.clone().unwrap_or_default();
        note(&mut next);
        if rec.as_ref() != Some(&next) {
            let _ = self.update_auto_record(id, note);
        }
    }

    /// R2: before a launch or run in environment `id` (locked, its exe checked), an automatic
    /// snapshot when a trigger of `on` fires: `engine` ([`engine_change`]), `installer` (the exe
    /// is an installer, unless nothing changed since the newest snapshot taken before a change)
    /// or `changed` (the newest snapshot is over a day old and the environment changed since; at
    /// most one walk a day, none over [`CHANGED_FILES_MAX`] entries, which the result reports). A
    /// run asks `installer` and `engine`; next to a live app it takes none and says why
    /// ([`ENGINE_SKIPPED_ON_RUN`]). Never in the designated Steam environment (its login
    /// files would be copied). None when `on` is off: the caller's result is unchanged. A
    /// snapshot that fails never fails the start; the value says why. The snapshot itself runs
    /// alone on the environment ([`crate::gate::exclusive_section`]).
    pub(crate) fn auto_snapshot_at_start(
        &self,
        id: &str,
        meta: &EnvMeta,
        exe: &str,
        args: &[String],
        site: StartSite,
        on: AutoTriggers,
    ) -> Option<Value> {
        if !on.any() {
            return None;
        }
        let t0 = Instant::now();
        if crate::steamlogin::designated(&self.home).as_deref() == Some(id) {
            return Some(
                json!({"triggers": [], "skipped": "the Steam sign-in environment is never snapshotted automatically (it holds the Steam login)",
                "ms": t0.elapsed().as_secs_f64() * 1000.0}),
            );
        }
        let host = dos_to_host(&meta.dir, exe).unwrap_or_default();
        let now = unix_secs();
        let launch = site == StartSite::Launch;
        let rec = self.auto_record(id);
        let mut next = rec.clone().unwrap_or_default();
        let mut fired: Vec<&str> = vec![];
        let mut why: Vec<String> = vec![];
        let mut out = json!({});
        let max = scan_max();
        let cutoff = |out: &mut Value, capped: bool| {
            if capped {
                out["cutoff"] = json!(format!(
                    "over {max} entries: not walked to the end, so no automatic snapshot that \
                     depends on it (env_snapshot takes one)"
                ));
            }
        };
        let joined = site == (StartSite::Run { joined: true });
        let mut engine_identity = None;
        // a run too: the first start after an engine update is often an agent's run,
        // and it records the new engine, so the next launch would find nothing to snapshot
        if let Some((w, e)) = self.engine_owed(id, &meta.dir, on) {
            if joined {
                // a snapshot would stop the live app: none, the change stays owed (the run
                // records no engine), and the result says so
                out["skipped"] = json!(ENGINE_SKIPPED_ON_RUN);
            } else {
                fired.push(TRIGGER_ENGINE);
                why.push(w);
                engine_identity = Some(e);
            }
        }
        // the app itself (what an install recorded) is opened again and again: not an installer.
        // A run looks at the exe's installer marks as a launch does (7z2604.exe, run
        // under its own name, took no snapshot); next to a live app only the name is asked,
        // since no snapshot is taken then anyway.
        let installer = on.installer
            && !crate::apps::is_recorded_app(&self.home, id, exe)
            && if joined {
                is_installer_name(exe, args)
            } else {
                is_installer(&meta.dir, &host, exe, args)
            };
        if installer && joined {
            // a snapshot would stop the live app: none, and no walk
            if out.get("skipped").is_none() {
                out["skipped"] = json!("an app is running in the environment");
            }
        } else if installer
            && next.installer_sha256 == installer_key(exe)
            && age(now, next.installer_at) < INSTALLER_REPEAT_S
        {
            // the same program again within hours (a setup tool opened again, a false
            // positive): another snapshot would only push older rollback points out. Not decided
            // by a walk: every real start writes into the environment (frames, registry, logs).
            out["skipped"] = json!(format!(
                "{} ran, but its snapshot from under {} h ago stands",
                file_name_lower(exe),
                INSTALLER_REPEAT_S / 3600
            ));
        } else if installer {
            fired.push(TRIGGER_INSTALLER);
            why.push(format!("{} ran", file_name_lower(exe)));
        }
        if on.changed && launch && fired.is_empty() {
            let newest = self
                .snapshot_list(id)
                .ok()
                .and_then(|l| l.into_iter().next());
            let old = newest
                .as_ref()
                .is_none_or(|s| age(now, s.created) >= CHANGED_AGE_S);
            if old && age(now, next.checked) >= CHANGED_AGE_S {
                // a snapshot stamped in the future says nothing about what changed since
                let since = newest.map(|s| s.created).filter(|&c| c <= now);
                let scan = tree_scan(&meta.dir, since, max);
                next.checked = now;
                next.files = Some(scan.entries as u64);
                cutoff(&mut out, scan.capped);
                if scan.unknown {
                    out["unknown"] = json!(true);
                }
                // a folder that could not be read counts as changed: a snapshot too many is
                // cheap, a missed one is not
                if !scan.capped && (scan.changed || scan.unknown) {
                    fired.push(TRIGGER_CHANGED);
                    why.push(
                        "a launch (changed since the last snapshot, a day or more ago)".to_string(),
                    );
                }
            }
            // not walked today: the last walk's cutoff still holds, and is said every time
            if out.get("cutoff").is_none() {
                cutoff(&mut out, next.files.is_some_and(|f| f > max as u64));
            }
        }
        if let Some(&trigger) = fired.first() {
            let reason = format!("before {}", why.join("; "));
            let taken = crate::gate::exclusive_section(|| {
                self.snapshot_take(id, &reason, true, Some(trigger))
            });
            match taken {
                Ok(v) => {
                    out["taken"] = v["snapshot"].clone();
                    out["pruned"] = v["pruned"].clone();
                    if let Some(e) = engine_identity {
                        next.engine_snapped = e;
                        if let Some(sid) = v["snapshot"]["id"].as_str()
                            && let Err(err) = self.update_arm(id, &meta.dir, sid, e)
                        {
                            out["error"] = json!(err.to_string());
                        }
                    }
                    if fired.contains(&TRIGGER_INSTALLER) {
                        next.installer_sha256 = installer_key(exe);
                        next.installer_name = file_name_lower(exe)
                            .chars()
                            .take(INSTALLER_NAME_MAX)
                            .collect();
                        next.installer_at = now;
                    }
                }
                Err(e) => out["error"] = json!(e.to_string()),
            }
        }
        // only the fields this start decided, onto the record as it is now: a start of another
        // session may have noted its engine meanwhile
        let seen = rec.clone().unwrap_or_default();
        if rec.as_ref() != Some(&next)
            && let Err(e) = self.update_auto_record(id, |r| {
                if (next.checked, next.files) != (seen.checked, seen.files) {
                    r.checked = next.checked;
                    r.files = next.files;
                }
                if next.engine_snapped != seen.engine_snapped {
                    r.engine_snapped = next.engine_snapped;
                }
                // (the key too: two installer snapshots within one second share the stamp)
                if (&next.installer_sha256, next.installer_at)
                    != (&seen.installer_sha256, seen.installer_at)
                {
                    r.installer_sha256 = next.installer_sha256.clone();
                    r.installer_name = next.installer_name.clone();
                    r.installer_at = next.installer_at;
                }
            })
        {
            out["record_error"] = json!(e.to_string());
        }
        out["triggers"] = json!(fired);
        out["ms"] = json!(t0.elapsed().as_secs_f64() * 1000.0);
        Some(out)
    }

    /// `app_rollback`: put back the environment's newest snapshot taken before a change (an
    /// installer, an engine change, a runtime install), or `to`. The result names it and why it
    /// was taken, and lists the other rollback points (newest first) in case that one already
    /// holds the broken state.
    pub fn app_rollback(&self, id: &str, to: Option<&str>) -> Result<Value> {
        self.meta(id)?;
        let list = self.snapshot_list(id)?;
        let target = match to {
            Some(to) => list.iter().find(|s| s.id == to).cloned().ok_or_else(|| {
                Error::NotFound(format!(
                    "snapshot {to:?} of environment {id} (env_snapshots lists them)"
                ))
            })?,
            None => {
                let is_engine = |s: &&SnapMeta| s.trigger.as_deref() == Some(TRIGGER_ENGINE);
                let at = list
                    .iter()
                    .position(|s| s.pre_change() && !is_engine(&s))
                    .ok_or_else(|| {
                        Error::NotFound(format!(
                            "no snapshot of environment {id} taken before an installer or runtime \
                         install to go back to (a snapshot from before an engine update is used \
                         only when named; env_snapshots lists its snapshots, app_rollback with \
                         snapshot picks one)"
                        ))
                    })?;
                let target = list[at].clone();
                // newer engine snapshots mean the default is older than the last update: the
                // caller chooses, knowing what each undoes
                let newer: Vec<String> = list[..at].iter().filter(is_engine).map(undoes).collect();
                if !newer.is_empty() {
                    return Err(Error::InvalidArgument(format!(
                        "nothing was changed: name the snapshot to go back to, because the last one \
                         taken before an install is older than an engine update. {}; {}",
                        newer.join("; "),
                        undoes(&target)
                    )));
                }
                target
            }
        };
        let others: Vec<&SnapMeta> = list
            .iter()
            .filter(|s| s.pre_change() && s.id != target.id)
            .collect();
        let v = self.env_undo(id, &target.id)?;
        let mut out = json!({"env": id, "rolled_back_to": target, "why": target.reason,
            "other_rollback_points": others,
            "old_discarded": v["old_discarded"], "timings_ms": v["timings_ms"]});
        for k in ["kept_copy", "kept_copy_error"] {
            if let Some(c) = v.get(k) {
                out[k] = c.clone();
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_restore_prune_and_forget() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("snap");
        std::fs::write(dir.join("drive_c/a.txt"), b"one").unwrap();
        let v = rt.env_snapshot(&id, "before\nthe update").unwrap();
        let s1 = v["snapshot"]["id"].as_str().unwrap().to_string();
        assert_eq!(v["snapshot"]["reason"], json!("beforethe update"), "{v}");
        // the environment changes after the snapshot
        std::fs::write(dir.join("drive_c/a.txt"), b"two").unwrap();
        std::fs::write(dir.join("drive_c/new.txt"), b"x").unwrap();
        let r = rt.env_restore(&id, &s1).unwrap();
        assert_eq!(r["restored"]["id"], json!(s1), "{r}");
        assert_eq!(std::fs::read(dir.join("drive_c/a.txt")).unwrap(), b"one");
        assert!(!dir.join("drive_c/new.txt").exists());
        // nothing left next to the environment directory but the trash
        let siblings: Vec<String> = std::fs::read_dir(dir.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("env."))
            .collect();
        assert!(siblings.is_empty(), "{siblings:?}");
        // bad and unknown ids
        assert!(matches!(
            rt.env_restore(&id, "../../x"),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            rt.env_restore(&id, "0011223344556677"),
            Err(Error::NotFound(_))
        ));
        // at most KEEP: the oldest go
        for _ in 0..KEEP + 1 {
            std::thread::sleep(Duration::from_millis(1100));
            rt.env_snapshot(&id, "").unwrap();
        }
        let list = rt.snapshot_list(&id).unwrap();
        assert_eq!(list.len(), KEEP);
        assert!(list.iter().all(|s| s.id != s1), "the oldest was pruned");
        assert_eq!(
            rt.env_snapshots(&id).unwrap()["snapshots"]
                .as_array()
                .unwrap()
                .len(),
            KEEP
        );
        // a snapshot directory without a valid record is not listed (nor restorable)
        let fake = rt.snapshots_root(&id).join("00000000000000aa");
        std::fs::create_dir_all(fake.join("prefix")).unwrap();
        assert_eq!(rt.snapshot_list(&id).unwrap().len(), KEEP);
        // vmmate's own rollback points are kept apart: one does not push out a person's
        let auto = rt.env_snapshot_kind(&id, "before something", true).unwrap();
        let list = rt.snapshot_list(&id).unwrap();
        assert_eq!(list.len(), KEEP + 1);
        assert_eq!(list.iter().filter(|s| s.auto).count(), 1, "{auto}");
        // a person's label "before ..." is still the person's
        rt.env_snapshot(&id, "before my change").unwrap();
        assert_eq!(
            rt.snapshot_list(&id)
                .unwrap()
                .iter()
                .filter(|s| s.auto)
                .count(),
            1
        );
        // a cut-short snapshot (no snapshot.json) is swept by the next take
        let stray = rt.snapshots_root(&id).join("00000000000000aa");
        std::fs::create_dir_all(stray.join("prefix")).unwrap();
        rt.env_snapshot(&id, "again").unwrap();
        assert!(!stray.exists());
        rt.forget_snapshots(&id);
        assert!(!rt.snapshots_root(&id).exists());
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Snapshots taken in the same second keep their take order (`seq`), so the rotation
    /// keeps the newest KEEP, the one just taken among them. Records written before `seq` existed
    /// sort below every one with it, by created and then id.
    #[test]
    fn same_second_snapshots_rotate_by_take_order() {
        let (rt, id, _dir, root) = super::super::tests::test_runtime("snapseq");
        let snaps = rt.snapshots_root(&id);
        // every snapshot of the environment stamped with the same second
        let same_second = |secs: u64| {
            for e in std::fs::read_dir(&snaps).unwrap().flatten() {
                let p = e.path().join("snapshot.json");
                let Ok(b) = std::fs::read(&p) else { continue };
                let mut v: Value = serde_json::from_slice(&b).unwrap();
                v["created"] = json!(secs);
                std::fs::write(&p, serde_json::to_vec(&v).unwrap()).unwrap();
            }
        };
        let mut taken = vec![];
        for i in 0..5 {
            let v = rt.env_snapshot(&id, &format!("mine {i}")).unwrap();
            taken.push(v["snapshot"]["id"].as_str().unwrap().to_string());
            assert_eq!(v["snapshot"]["seq"], json!(i + 1), "{v}");
            same_second(1_000);
        }
        let list = rt.snapshot_list(&id).unwrap();
        let ids: Vec<&str> = list.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, [&taken[4], &taken[3], &taken[2]]);
        assert!(list.windows(2).all(|w| w[0].seq > w[1].seq));
        // two records from before seq (none in the file), of a later second than the others: below
        // every one with seq, by created and then id
        for (sid, created) in [
            ("00000000000000aa", 2_000),
            ("00000000000000bb", 2_000),
            ("00000000000000cc", 1_500),
        ] {
            std::fs::create_dir_all(snaps.join(sid)).unwrap();
            std::fs::write(
                snaps.join(sid).join("snapshot.json"),
                json!({"id": sid, "env": id, "created": created, "reason": "mine", "base": "t"})
                    .to_string(),
            )
            .unwrap();
        }
        let ids: Vec<String> = rt
            .snapshot_list(&id)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(
            ids,
            [
                taken[4].as_str(),
                &taken[3],
                &taken[2],
                "00000000000000bb",
                "00000000000000aa",
                "00000000000000cc"
            ]
        );
        // the next take follows the highest seq, and the rotation keeps it and the two before it
        let v = rt.env_snapshot(&id, "mine 5").unwrap();
        assert_eq!(v["snapshot"]["seq"], json!(6), "{v}");
        let last = v["snapshot"]["id"].as_str().unwrap().to_string();
        let ids: Vec<String> = rt
            .snapshot_list(&id)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids, [last.as_str(), &taken[4], &taken[3]]);
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn meta_without_auto_defaults_from_the_reason() {
        let m: SnapMeta = serde_json::from_str(
            r#"{"id":"0123456789abcdef","env":"e","created":1,"reason":"before vcredist-x64","base":"b"}"#,
        )
        .unwrap();
        assert!(m.auto);
        let m: SnapMeta = serde_json::from_str(
            r#"{"id":"0123456789abcdef","env":"e","created":1,"reason":"mine","base":"b"}"#,
        )
        .unwrap();
        assert!(!m.auto);
        let m: SnapMeta = serde_json::from_str(
            r#"{"id":"0123456789abcdef","env":"e","created":1,"reason":"before x","base":"b","auto":false}"#,
        )
        .unwrap();
        assert!(!m.auto);
    }

    thread_local! {
        /// The next `swap_dirs` on this thread fails (a failed restore's path).
        pub(super) static FAIL_SWAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// The walk's entry cap on this thread (none: CHANGED_FILES_MAX).
        pub(super) static SCAN_MAX: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
        /// VMMATE_AUTO_SNAPSHOT on or off for the rotation on this thread (none: the variable).
        pub(super) static AUTO_ON: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    }

    fn all() -> AutoTriggers {
        AutoTriggers::parse(Some("1"))
    }

    fn only(t: &str) -> AutoTriggers {
        AutoTriggers::parse(Some(t))
    }

    /// A launch's two steps: the automatic snapshot, then its command records the engine.
    fn launch(rt: &Runtime, id: &str, exe: &str, on: AutoTriggers) -> Option<Value> {
        let meta = rt.meta(id).unwrap();
        let v = rt.auto_snapshot_at_start(id, &meta, exe, &[], StartSite::Launch, on);
        rt.auto_note_start(id, &meta.dir, on);
        v
    }

    #[test]
    fn the_switch_parses_all_some_or_none() {
        for off in [None, Some(""), Some("0"), Some(" 0 "), Some("nonsense")] {
            assert!(!AutoTriggers::parse(off).any(), "{off:?}");
        }
        assert_eq!(
            all(),
            AutoTriggers {
                installer: true,
                engine: true,
                changed: true
            }
        );
        assert_eq!(
            AutoTriggers::parse(Some("installer, Engine,bogus")),
            AutoTriggers {
                installer: true,
                engine: true,
                changed: false
            }
        );
        assert!(only("changed").changed);
        assert!(!only("changed").installer);
    }

    #[test]
    fn installer_names() {
        let no: [String; 0] = [];
        for exe in [
            "C:\\x\\setup.exe",
            "C:\\x\\Game_Installer.EXE",
            "msiexec",
            "C:\\windows\\system32\\msiexec.exe",
            "C:\\x\\pack.msi",
        ] {
            assert!(is_installer_name(exe, &no), "{exe}");
        }
        assert!(!is_installer_name("C:\\Games\\game.exe", &no));
        assert!(is_installer_name(
            "cmd.exe",
            &["/c".to_string(), "C:\\x\\Pack.MSI".to_string()]
        ));
    }

    #[test]
    fn switch_off_takes_no_snapshot_and_leaves_no_record() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("asoff");
        let exe = dir.join("drive_c/setup.exe");
        std::fs::write(&exe, b"MZ Inno Setup").unwrap();
        assert!(launch(&rt, &id, "C:\\setup.exe", AutoTriggers::default()).is_none());
        let meta = rt.meta(&id).unwrap();
        let run = rt.auto_snapshot_at_start(
            &id,
            &meta,
            "C:\\setup.exe",
            &[],
            StartSite::Run { joined: false },
            AutoTriggers::default(),
        );
        assert!(run.is_none());
        assert!(rt.snapshot_list(&id).unwrap().is_empty());
        assert!(!rt.auto_record_path(&id).exists());
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_installer_by_name_or_marks_is_snapshotted_first() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("asinst");
        let setup = dir.join("drive_c/setup.exe");
        std::fs::write(&setup, b"MZ plain").unwrap();
        let v = launch(&rt, &id, "C:\\setup.exe", only("installer")).unwrap();
        assert_eq!(v["triggers"], json!(["installer"]), "{v}");
        assert_eq!(v["taken"]["trigger"], json!("installer"), "{v}");
        assert_eq!(v["taken"]["reason"], json!("before setup.exe ran"), "{v}");
        assert_eq!(v["taken"]["auto"], json!(true), "{v}");
        // marks in the bytes: an Inno Setup installer with a plain name
        let inno = dir.join("drive_c/tool.exe");
        std::fs::write(&inno, b"MZ....Inno Setup Setup Data").unwrap();
        let v = launch(&rt, &id, "C:\\tool.exe", only("installer")).unwrap();
        assert_eq!(v["triggers"], json!(["installer"]), "{v}");
        // a program: nothing
        let game = dir.join("drive_c/game.exe");
        std::fs::write(&game, b"MZ just a game").unwrap();
        let v = launch(&rt, &id, "C:\\game.exe", only("installer")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        assert!(v.get("taken").is_none(), "{v}");
        // a run looks at the marks too, as a launch does (7z2604.exe); next to a live app
        // the name only
        let meta = rt.meta(&id).unwrap();
        let run = |exe: &str, joined: bool| {
            rt.auto_snapshot_at_start(
                &id,
                &meta,
                exe,
                &[],
                StartSite::Run { joined },
                only("installer"),
            )
            .unwrap()
        };
        // (an installer this test has not started yet: the one launched above is inside the 6 h
        // repeat guard, INSTALLER_REPEAT_S)
        std::fs::write(dir.join("drive_c/setup2.exe"), b"MZ plain").unwrap();
        // by id, not by count: the rotation keeps KEEP snapshots, so a new one prunes the oldest
        let ids = || -> Vec<String> {
            rt.snapshot_list(&id)
                .unwrap()
                .into_iter()
                .map(|s| s.id)
                .collect()
        };
        let v = run("C:\\setup2.exe", false);
        assert_eq!(v["taken"]["trigger"], json!("installer"), "{v}");
        assert_eq!(v["taken"]["reason"], json!("before setup2.exe ran"), "{v}");
        let s2 = v["taken"]["id"].as_str().unwrap().to_string();
        assert!(ids().contains(&s2), "{v}");
        // next to a live app: skipped, the app is not stopped, no snapshot taken or pruned
        let at = ids();
        let v = run("C:\\setup2.exe", true);
        assert!(v.get("taken").is_none(), "{v}");
        assert!(v["skipped"].as_str().unwrap().contains("running"), "{v}");
        assert_eq!(ids(), at);
        // an installer by its marks only (a plain name never launched before): a run takes the
        // snapshot too; next to a live app, where only the name is asked, it is no installer
        let inno2 = dir.join("drive_c/tool2.exe");
        std::fs::write(&inno2, b"MZ....Inno Setup Setup Data").unwrap();
        let v = run("C:\\tool2.exe", true);
        assert_eq!(v["triggers"], json!([]), "{v}");
        assert!(v.get("taken").is_none(), "{v}");
        assert_eq!(ids(), at);
        let v = run("C:\\tool2.exe", false);
        assert_eq!(v["triggers"], json!(["installer"]), "{v}");
        assert_eq!(v["taken"]["reason"], json!("before tool2.exe ran"), "{v}");
        let t2 = v["taken"]["id"].as_str().unwrap().to_string();
        let now = ids();
        assert!(now.contains(&t2) && now.contains(&s2), "{v}");
        // the app an install recorded is the app, whatever its name: no snapshot at each open
        crate::apps::write_record(
            &rt.home,
            &id,
            &[json!({"name": "S", "exe": "C:\\SETUP.exe"})],
        );
        let v = launch(&rt, &id, "C:\\setup.exe", only("installer")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_engine_build_change_is_snapshotted_at_the_next_launch() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("aseng");
        let build = root.join("engine/Contents/Resources/BUILD");
        std::fs::create_dir_all(build.parent().unwrap()).unwrap();
        std::fs::write(&build, b"41\n").unwrap();
        let game = dir.join("drive_c/game.exe");
        std::fs::write(&game, b"MZ").unwrap();
        // the first start under the switch only records the build
        let v = launch(&rt, &id, "C:\\game.exe", only("engine")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        assert_eq!(rt.auto_record(&id).unwrap().engine_build, 41);
        let v = launch(&rt, &id, "C:\\game.exe", only("engine")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        std::fs::write(&build, b"42\n").unwrap();
        let v = launch(&rt, &id, "C:\\game.exe", only("engine")).unwrap();
        assert_eq!(v["taken"]["trigger"], json!("engine"), "{v}");
        assert!(
            v["taken"]["reason"]
                .as_str()
                .unwrap()
                .contains("build 41 to 42"),
            "{v}"
        );
        assert_eq!(rt.auto_record(&id).unwrap().engine_build, 42);
        let v = launch(&rt, &id, "C:\\game.exe", only("engine")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        // an unreadable BUILD (0) never fires and keeps the last known build
        std::fs::remove_file(&build).unwrap();
        let v = launch(&rt, &id, "C:\\game.exe", only("engine")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        assert_eq!(rt.auto_record(&id).unwrap().engine_build, 42);
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_changed_environment_with_an_old_snapshot_is_snapshotted() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("aschg");
        let game = dir.join("drive_c/game.exe");
        std::fs::write(&game, b"MZ").unwrap();
        // no snapshot yet: one is taken
        let v = launch(&rt, &id, "C:\\game.exe", only("changed")).unwrap();
        assert_eq!(v["taken"]["trigger"], json!("changed"), "{v}");
        let first = v["taken"]["id"].as_str().unwrap().to_string();
        assert!(rt.auto_record(&id).unwrap().checked > 0);
        // a fresh snapshot: nothing (and no walk)
        let v = launch(&rt, &id, "C:\\game.exe", only("changed")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        // a day later, after a change: one more
        let snap_json = rt.snapshots_root(&id).join(&first).join("snapshot.json");
        let mut m: Value = serde_json::from_slice(&std::fs::read(&snap_json).unwrap()).unwrap();
        m["created"] = json!(unix_secs() - CHANGED_AGE_S - 10);
        std::fs::write(&snap_json, m.to_string()).unwrap();
        // walked recently: not again within a day
        let v = launch(&rt, &id, "C:\\game.exe", only("changed")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        rt.update_auto_record(&id, |r| r.checked = 0).unwrap();
        std::fs::write(dir.join("drive_c/save.dat"), b"x").unwrap();
        let v = launch(&rt, &id, "C:\\game.exe", only("changed")).unwrap();
        assert_eq!(v["taken"]["trigger"], json!("changed"), "{v}");
        // a changed one is not a rollback point
        assert!(
            !rt.snapshot_list(&id)
                .unwrap()
                .iter()
                .any(SnapMeta::pre_change)
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tree_scan_counts_to_the_cap_and_sees_newer_entries() {
        let root = std::env::temp_dir().join(format!("vmm-scan-{}", new_id()));
        for d in 0..3 {
            for f in 0..4 {
                let p = root.join(format!("d{d}"));
                std::fs::create_dir_all(&p).unwrap();
                std::fs::write(p.join(format!("f{f}")), b"x").unwrap();
            }
        }
        std::os::unix::fs::symlink("/", root.join("d0/up")).unwrap();
        // 3 dirs + 12 files + 1 link (not followed)
        let s = tree_scan(&root, None, 1000);
        assert_eq!(
            (s.entries, s.changed, s.capped, s.unknown),
            (16, true, false, false)
        );
        let s = tree_scan(&root, Some(unix_secs() + 3600), 1000);
        assert_eq!(s.entries, 16);
        assert!(s.unchanged(), "{s:?}");
        let s = tree_scan(&root, Some(unix_secs() + 3600), 5);
        assert_eq!(s.entries, 6);
        assert!(s.capped && !s.unchanged(), "{s:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A folder the walk cannot open (or one too deep) makes it unknown,
    /// never unchanged; only the chain of parents is open, so thousands of sibling folders cost
    /// one descriptor each in turn.
    #[test]
    fn tree_scan_reports_unreadable_and_deep_folders_as_unknown() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("vmm-scanu-{}", new_id()));
        for d in 0..3000 {
            std::fs::create_dir_all(root.join(format!("many/d{d}"))).unwrap();
        }
        let later = Some(unix_secs() + 3600);
        let s = tree_scan(&root, later, 100_000);
        assert_eq!(s.entries, 3001);
        assert!(s.unchanged(), "{s:?}");
        let locked = root.join("locked");
        std::fs::create_dir_all(locked.join("inside")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let s = tree_scan(&root, later, 100_000);
        assert!(s.unknown && !s.unchanged(), "{s:?}");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&locked).unwrap();
        let mut deep = root.join("deep");
        for i in 0..SCAN_DEPTH_MAX + 4 {
            deep = deep.join(format!("{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        let s = tree_scan(&root, later, 100_000);
        assert!(s.unknown && !s.unchanged(), "{s:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The clone cost the `changed` cap rests on: prints the walk's and clonefile's ms per 1 000
    /// entries for a synthetic tree (run on the Mac; numbers go to no-bottles.md).
    #[test]
    fn clone_cost_probe() {
        let root = std::env::temp_dir().join(format!("vmm-clonecost-{}", new_id()));
        let src = root.join("src");
        for d in 0..50 {
            let p = src.join(format!("d{d}"));
            std::fs::create_dir_all(&p).unwrap();
            for f in 0..100 {
                std::fs::write(p.join(format!("f{f}.dll")), [0u8; 512]).unwrap();
            }
        }
        let t = Instant::now();
        let n = tree_scan(&src, None, CHANGED_FILES_MAX).entries;
        let walk = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(n, 5050);
        let t = Instant::now();
        crate::env::clone_tree(&src, &root.join("dst")).unwrap();
        let clone = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            tree_scan(&root.join("dst"), None, CHANGED_FILES_MAX).entries,
            n
        );
        eprintln!(
            "clone_cost_probe: {n} entries, walk {walk:.1} ms ({:.2} ms/1000), clonefile {clone:.1} ms ({:.2} ms/1000)",
            walk * 1000.0 / n as f64,
            clone * 1000.0 / n as f64
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rotation_keeps_the_newest_snapshot_taken_before_a_change() {
        let (rt, id, _dir, root) = super::super::tests::test_runtime("asrot");
        // the oldest pre-change one is pinned only while the switch is on
        AUTO_ON.with(|a| a.set(Some(true)));
        let pre = rt
            .snapshot_take(&id, "before setup.exe ran", true, Some(TRIGGER_INSTALLER))
            .unwrap()["snapshot"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        for _ in 0..KEEP + 1 {
            std::thread::sleep(Duration::from_millis(1100));
            rt.snapshot_take(&id, "before a launch", true, Some(TRIGGER_CHANGED))
                .unwrap();
        }
        let autos: Vec<SnapMeta> = rt
            .snapshot_list(&id)
            .unwrap()
            .into_iter()
            .filter(|s| s.auto)
            .collect();
        // the oldest pre-change one is kept apart: KEEP counts only the newer ones
        assert_eq!(autos.len(), KEEP + 1, "{autos:?}");
        assert!(autos.iter().any(|s| s.id == pre), "{autos:?}");
        // a newer pre-change one is kept too, and the oldest still stays
        std::thread::sleep(Duration::from_millis(1100));
        let pre2 = rt
            .snapshot_take(&id, "before the engine update", true, Some(TRIGGER_ENGINE))
            .unwrap()["snapshot"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let ids: Vec<String> = rt
            .snapshot_list(&id)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert!(
            ids.contains(&pre2) && ids.contains(&pre) && ids.len() == KEEP + 1,
            "{ids:?}"
        );
        // more false positives never push out the oldest or the newest pre-change one
        for _ in 0..KEEP {
            std::thread::sleep(Duration::from_millis(1100));
            rt.snapshot_take(&id, "before setup.exe ran", true, Some(TRIGGER_INSTALLER))
                .unwrap();
        }
        let ids: Vec<String> = rt
            .snapshot_list(&id)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert!(ids.contains(&pre) && ids.len() == KEEP + 1, "{ids:?}");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_goes_to_the_newest_pre_change_snapshot() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("asrb");
        let file = dir.join("drive_c/app.exe");
        std::fs::write(&file, b"good").unwrap();
        // nothing to go back to: a person's snapshot is not a rollback point
        let mine = rt.env_snapshot(&id, "mine").unwrap()["snapshot"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(matches!(
            rt.app_rollback(&id, None),
            Err(Error::NotFound(_))
        ));
        let setup = dir.join("drive_c/setup.exe");
        std::fs::write(&setup, b"MZ").unwrap();
        let v = launch(&rt, &id, "C:\\setup.exe", only("installer")).unwrap();
        let pre = v["taken"]["id"].as_str().unwrap().to_string();
        // the installer breaks the app
        std::fs::remove_file(&file).unwrap();
        let r = rt.app_rollback(&id, None).unwrap();
        assert_eq!(r["rolled_back_to"]["id"], json!(pre), "{r}");
        assert_eq!(r["why"], json!("before setup.exe ran"), "{r}");
        assert_eq!(std::fs::read(&file).unwrap(), b"good");
        // an unknown or bad id
        assert!(matches!(
            rt.app_rollback(&id, Some("0011223344556677")),
            Err(Error::NotFound(_))
        ));
        assert!(rt.app_rollback(&id, Some("../x")).is_err());
        // a failed swap leaves the environment as it was, and nothing next to it
        std::fs::write(&file, b"after").unwrap();
        FAIL_SWAP.with(|f| f.set(true));
        let failed = rt.app_rollback(&id, Some(&mine));
        FAIL_SWAP.with(|f| f.set(false));
        assert!(failed.is_err(), "{failed:?}");
        assert_eq!(std::fs::read(&file).unwrap(), b"after");
        let strays: Vec<String> = std::fs::read_dir(dir.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".restore-"))
            .collect();
        assert!(strays.is_empty(), "{strays:?}");
        // the person's snapshot by id
        let r = rt.app_rollback(&id, Some(&mine)).unwrap();
        assert_eq!(r["rolled_back_to"]["id"], json!(mine), "{r}");
        assert_eq!(std::fs::read(&file).unwrap(), b"good");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn trigger_round_trips_and_marks_pre_change() {
        let m: SnapMeta = serde_json::from_str(
            r#"{"id":"0123456789abcdef","env":"e","created":1,"reason":"before a launch","base":"b","auto":true,"trigger":"changed"}"#,
        )
        .unwrap();
        assert!(m.auto && !m.pre_change());
        assert!(
            serde_json::to_string(&m)
                .unwrap()
                .contains("\"trigger\":\"changed\"")
        );
        let m: SnapMeta = serde_json::from_str(
            r#"{"id":"0123456789abcdef","env":"e","created":1,"reason":"before vcredist-x64","base":"b"}"#,
        )
        .unwrap();
        assert!(m.pre_change());
        assert!(!serde_json::to_string(&m).unwrap().contains("trigger"));
    }

    /// A start that booted the new engine records it once its rollback
    /// point exists, so the next launch takes no "before the engine update" snapshot of an already
    /// updated prefix. A start that could not take that snapshot records nothing: the change
    /// stays owed and the next start that can takes it (never a new BUILD without a rollback point).
    /// This covers an engine without wine.inf only, where the BUILD decides: if the start whose
    /// snapshot failed did boot 42, the next launch's snapshot is of a prefix 42 already ran, still
    /// labelled "before the engine update (41 to 42)". With wine.inf that boot updates
    /// the prefix stamp, nothing is pending, nothing is owed and nothing is taken
    /// (`engine_change_decisions`).
    #[test]
    fn a_start_that_booted_the_new_engine_leaves_nothing_to_snapshot() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("asrun");
        let build = root.join("engine/Contents/Resources/BUILD");
        std::fs::create_dir_all(build.parent().unwrap()).unwrap();
        std::fs::write(&build, b"41\n").unwrap();
        std::fs::write(dir.join("drive_c/game.exe"), b"MZ").unwrap();
        launch(&rt, &id, "C:\\game.exe", only("engine")).unwrap();
        std::fs::write(&build, b"42\n").unwrap();
        // a start on build 42 whose engine snapshot was not taken: 41 stays recorded
        rt.auto_note_start(&id, &dir, only("engine"));
        assert_eq!(rt.auto_record(&id).unwrap().engine_build, 41);
        let v = launch(&rt, &id, "C:\\game.exe", only("engine")).unwrap();
        assert_eq!(v["taken"]["trigger"], json!("engine"), "{v}");
        assert_eq!(rt.auto_record(&id).unwrap().engine_build, 42);
        let v = launch(&rt, &id, "C:\\game.exe", only("engine")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        // the switch off: nothing recorded
        std::fs::write(&build, b"43\n").unwrap();
        rt.auto_note_start(&id, &dir, AutoTriggers::default());
        assert_eq!(rt.auto_record(&id).unwrap().engine_build, 42);
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// With wine.inf, only a pending prefix update fires, once per
    /// engine, and again after a failed snapshot (engine_snapped is set only on success).
    #[test]
    fn engine_change_decisions() {
        let rec = |build, snapped| AutoRecord {
            engine_build: build,
            engine_snapped: snapped,
            ..AutoRecord::default()
        };
        // pending: fires (labelled with the BUILD change when there is one), also with no record
        let r41 = rec(41, [0, 0]);
        assert_eq!(
            engine_change(Some(&r41), 42, 7, Some(true)).as_deref(),
            Some("the engine update (build 41 to 42)")
        );
        assert_eq!(
            engine_change(None, 42, 7, Some(true)).as_deref(),
            Some("the engine's prefix update")
        );
        // nothing pending (a run already updated the prefix): never, whatever the BUILD says
        assert_eq!(engine_change(Some(&r41), 42, 7, Some(false)), None);
        // taken for this engine: not again while the update never lands
        assert_eq!(
            engine_change(Some(&rec(42, [42, 7])), 42, 7, Some(true)),
            None
        );
        // a failed snapshot left engine_snapped as it was: tried again
        assert!(engine_change(Some(&rec(42, [41, 3])), 42, 7, Some(true)).is_some());
        // no wine.inf: the BUILD at the last start decides
        assert!(engine_change(Some(&r41), 42, 0, None).is_some());
        assert_eq!(engine_change(Some(&rec(42, [0, 0])), 42, 0, None), None);
        assert_eq!(engine_change(Some(&rec(41, [42, 0])), 42, 0, None), None);
        assert_eq!(engine_change(None, 42, 0, None), None);
        assert_eq!(engine_change(Some(&rec(0, [0, 0])), 42, 0, None), None);
    }

    /// The same installer opened again within 6 h takes no new snapshot
    /// (a real start always writes into the environment, so no walk decides it); another exe
    /// does, and so does the same one later. A rollback lists the other rollback points.
    #[test]
    fn the_same_installer_within_hours_takes_no_new_snapshot() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("asskip");
        std::fs::create_dir_all(dir.join("drive_c/b")).unwrap();
        std::fs::write(dir.join("drive_c/setup.exe"), b"MZ").unwrap();
        std::fs::write(dir.join("drive_c/b/setup.exe"), b"MZ").unwrap();
        let v = launch(&rt, &id, "C:\\setup.exe", only("installer")).unwrap();
        let s1 = v["taken"]["id"].as_str().unwrap().to_string();
        // what the start writes does not matter
        std::fs::write(dir.join("drive_c/new.dll"), b"x").unwrap();
        let v = launch(&rt, &id, "C:\\SETUP.EXE", only("installer")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        assert!(v["skipped"].as_str().unwrap().contains("stands"), "{v}");
        let v = launch(&rt, &id, "C:\\b\\setup.exe", only("installer")).unwrap();
        let s2 = v["taken"]["id"].as_str().unwrap().to_string();
        // the record names the newest installer snapshot's exe, also when both were taken within
        // one second (FX1: the record kept the first exe when the stamps matched, which this
        // assertion hid by expecting it; a slow run crossed a second and failed check48e-1)
        assert_eq!(
            rt.auto_record(&id).unwrap().installer_sha256,
            installer_key("C:\\b\\setup.exe")
        );
        let v = launch(&rt, &id, "C:\\B\\SETUP.EXE", only("installer")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        // the same exe again after 6 h
        rt.update_auto_record(&id, |r| {
            r.installer_at = unix_secs() - INSTALLER_REPEAT_S - 1;
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        let v = launch(&rt, &id, "C:\\b\\setup.exe", only("installer")).unwrap();
        let s3 = v["taken"]["id"].as_str().unwrap().to_string();
        let r = rt.app_rollback(&id, None).unwrap();
        assert_eq!(r["rolled_back_to"]["id"], json!(s3), "{r}");
        let mut others: Vec<&str> = r["other_rollback_points"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        others.sort();
        let mut want = vec![s1.as_str(), s2.as_str()];
        want.sort();
        assert_eq!(others, want, "{r}");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An environment over the entry cap takes no "changed" snapshot and
    /// says so at every launch, not only the one that walked.
    #[test]
    fn the_entry_cutoff_is_reported_every_time() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("ascut");
        for i in 0..10 {
            std::fs::write(dir.join(format!("drive_c/f{i}")), b"x").unwrap();
        }
        SCAN_MAX.with(|m| m.set(Some(3)));
        let first = launch(&rt, &id, "C:\\f0", only("changed")).unwrap();
        let second = launch(&rt, &id, "C:\\f0", only("changed")).unwrap();
        SCAN_MAX.with(|m| m.set(None));
        for v in [&first, &second] {
            assert_eq!(v["triggers"], json!([]), "{v}");
            assert!(
                v["cutoff"].as_str().unwrap().contains("over 3 entries"),
                "{v}"
            );
        }
        assert!(rt.snapshot_list(&id).unwrap().is_empty());
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The designated Steam environment is never snapshotted
    /// automatically (its login files would be copied under snapshots/).
    #[test]
    fn the_steam_environment_is_never_snapshotted_automatically() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("assteam");
        std::fs::write(dir.join("drive_c/setup.exe"), b"MZ").unwrap();
        let p = crate::steamlogin::designation_path(&rt.home);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, format!("{id}\n1\n")).unwrap();
        let v = launch(&rt, &id, "C:\\setup.exe", all()).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        assert!(v["skipped"].as_str().unwrap().contains("Steam"), "{v}");
        assert!(rt.snapshot_list(&id).unwrap().is_empty());
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A snapshot's `created` moved to `at` (unix seconds), as if it was taken then.
    fn stamp(rt: &Runtime, id: &str, snap: &str, at: u64) {
        let p = rt.snapshots_root(id).join(snap).join("snapshot.json");
        let mut m: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        m["created"] = json!(at);
        std::fs::write(&p, m.to_string()).unwrap();
    }

    fn take_pre(rt: &Runtime, id: &str) -> String {
        rt.env_snapshot_kind(id, "before Visual C++", true).unwrap()["snapshot"]["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn names_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A removal cut short never leaves a listed (or restorable) snapshot, and the next
    /// take sweeps what it left.
    #[test]
    fn a_half_deleted_snapshot_is_never_listed_or_restored() {
        let (rt, id, _dir, root) = super::super::tests::test_runtime("ashalf");
        let s1 = rt.env_snapshot(&id, "mine").unwrap()["snapshot"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let snaps = rt.snapshots_root(&id);
        // what an interrupted prune leaves now: the renamed folder, its snapshot.json still in it,
        // part of its prefix gone
        let aside = snaps.join(format!("{DELETING}{s1}-0123456789abcdef"));
        std::fs::rename(snaps.join(&s1), &aside).unwrap();
        let _ = std::fs::remove_dir_all(aside.join("prefix/drive_c"));
        assert!(aside.join("snapshot.json").is_file());
        assert!(rt.snapshot_list(&id).unwrap().is_empty());
        assert!(matches!(
            rt.app_rollback(&id, Some(&s1)),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(rt.env_restore(&id, &s1), Err(Error::NotFound(_))));
        // an environment's whole folder cut short the same way
        let gone = rt
            .home
            .join(SNAP_DIR)
            .join(format!("{DELETING}00112233445566ee-0123456789abcdef"));
        std::fs::create_dir_all(gone.join("0123456789abcdef/prefix")).unwrap();
        // the next take sweeps both, and its own prune leaves nothing aside
        for _ in 0..KEEP + 1 {
            rt.env_snapshot(&id, "mine").unwrap();
        }
        assert!(!aside.exists() && !gone.exists());
        assert_eq!(rt.snapshot_list(&id).unwrap().len(), KEEP);
        let left: Vec<String> = names_in(&snaps)
            .into_iter()
            .chain(names_in(&rt.home.join(SNAP_DIR)))
            .filter(|n| n.starts_with(DELETING))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        // a removal whose rename fails reports it (the take then does not list it as pruned)
        assert!(!discard_snapshot_dir(&snaps.join("0123456789abcdef")));
        // env_destroy's removal goes the same way
        rt.forget_snapshots(&id);
        assert!(!snaps.exists());
        assert!(names_in(&rt.home.join(SNAP_DIR)).is_empty());
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// With the switch off, runtime installs' snapshots rotate like any others (ten
    /// installs leave KEEP and pin none); with it on, the oldest pre-change one stays for at
    /// most PIN_MAX_AGE_S.
    #[test]
    fn the_oldest_pre_change_snapshot_is_pinned_only_with_the_switch_on_and_not_for_ever() {
        let now = unix_secs();
        AUTO_ON.with(|a| a.set(Some(false)));
        let (rt, id, _dir, root) = super::super::tests::test_runtime("aspin0");
        let first = take_pre(&rt, &id);
        stamp(&rt, &id, &first, now - 1000);
        for _ in 0..10 {
            take_pre(&rt, &id);
        }
        let ids: Vec<String> = rt
            .snapshot_list(&id)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids.len(), KEEP, "{ids:?}");
        assert!(!ids.contains(&first), "{ids:?}");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);

        AUTO_ON.with(|a| a.set(Some(true)));
        let (rt, id, _dir, root) = super::super::tests::test_runtime("aspin1");
        let first = take_pre(&rt, &id);
        stamp(&rt, &id, &first, now - 1000);
        for _ in 0..KEEP {
            take_pre(&rt, &id);
        }
        let ids: Vec<String> = rt
            .snapshot_list(&id)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids.len(), KEEP + 1, "{ids:?}");
        assert!(ids.contains(&first), "{ids:?}");
        // past the age limit it rotates out at the next take
        stamp(&rt, &id, &first, now - PIN_MAX_AGE_S - 1);
        take_pre(&rt, &id);
        let ids: Vec<String> = rt
            .snapshot_list(&id)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids.len(), KEEP, "{ids:?}");
        assert!(!ids.contains(&first), "{ids:?}");
        AUTO_ON.with(|a| a.set(None));
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An installer path of any length keeps auto.json under its read cap (the exe is
    /// kept as a hash and a short name), so the record stays readable.
    #[test]
    fn a_long_installer_path_keeps_the_record_readable() {
        let (rt, id, _dir, root) = super::super::tests::test_runtime("aslong");
        let exe = format!("C:\\{}\\{}\\Setup.exe", "d".repeat(1950), "e".repeat(1950));
        assert!(exe.len() > 3900);
        let v = launch(&rt, &id, &exe, only("installer")).unwrap();
        assert_eq!(v["taken"]["trigger"], json!("installer"), "{v}");
        assert!(v.get("record_error").is_none(), "{v}");
        let size = std::fs::metadata(rt.auto_record_path(&id)).unwrap().len();
        assert!(size < 1024, "{size}");
        let r = rt.auto_record(&id).unwrap();
        assert_eq!(r.installer_name, "setup.exe");
        assert_eq!(r.installer_sha256, installer_key(&exe.to_ascii_uppercase()));
        // the dedupe still works on it
        let v = launch(&rt, &id, &exe, only("installer")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        assert!(v["skipped"].as_str().unwrap().contains("stands"), "{v}");
        // a name over the display cap is cut
        let long_name = format!("C:\\{}setup.exe", "n".repeat(200));
        rt.update_auto_record(&id, |r| r.installer_at = 0).unwrap();
        launch(&rt, &id, &long_name, only("installer")).unwrap();
        assert_eq!(
            rt.auto_record(&id).unwrap().installer_name.chars().count(),
            INSTALLER_NAME_MAX
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A stamp in the future (the clock went back) counts as expired: the installer
    /// dedupe and the `changed` walk's day both fire again.
    #[test]
    fn a_stamp_in_the_future_counts_as_expired() {
        assert_eq!(age(10, 4), 6);
        assert_eq!(age(10, 11), u64::MAX);
        let (rt, id, dir, root) = super::super::tests::test_runtime("asclock");
        std::fs::write(dir.join("drive_c/setup.exe"), b"MZ").unwrap();
        std::fs::write(dir.join("drive_c/game.exe"), b"MZ").unwrap();
        let tomorrow = unix_secs() + 86_400;
        launch(&rt, &id, "C:\\setup.exe", only("installer")).unwrap();
        rt.update_auto_record(&id, |r| r.installer_at = tomorrow)
            .unwrap();
        let v = launch(&rt, &id, "C:\\setup.exe", only("installer")).unwrap();
        assert_eq!(v["taken"]["trigger"], json!("installer"), "{v}");
        // changed: the newest snapshot and the last walk both stamped tomorrow
        let newest = rt.snapshot_list(&id).unwrap()[0].id.clone();
        stamp(&rt, &id, &newest, tomorrow);
        rt.update_auto_record(&id, |r| r.checked = tomorrow)
            .unwrap();
        let v = launch(&rt, &id, "C:\\game.exe", only("changed")).unwrap();
        assert_eq!(v["taken"]["trigger"], json!("changed"), "{v}");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Auto.json's read-modify-write is serialised (no lost update across threads),
    /// its lock file is never followed through a link, and a write file left over an hour is
    /// swept while a recent one stays.
    #[test]
    fn auto_record_writers_are_serialised_and_leftovers_swept() {
        let (rt, id, _dir, root) = super::super::tests::test_runtime("aslock");
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..25 {
                        rt.update_auto_record(&id, |r| r.checked += 1).unwrap();
                    }
                });
            }
        });
        assert_eq!(rt.auto_record(&id).unwrap().checked, 200);
        let snaps = rt.snapshots_root(&id);
        let old = snaps.join(format!("{AUTO_RECORD}.0000000000000001"));
        let new = snaps.join(format!("{AUTO_RECORD}.0000000000000002"));
        std::fs::write(&old, b"{}").unwrap();
        std::fs::write(&new, b"{}").unwrap();
        let past = std::time::SystemTime::now() - Duration::from_secs(AUTO_TMP_STALE_S + 60);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(past)
            .unwrap();
        rt.update_auto_record(&id, |r| r.checked += 1).unwrap();
        assert!(!old.exists() && new.exists());
        // a link as the lock file: refused, the record unchanged
        let lock = snaps.join(AUTO_LOCK);
        std::fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), &lock).unwrap();
        assert!(rt.update_auto_record(&id, |r| r.checked = 0).is_err());
        assert_eq!(rt.auto_record(&id).unwrap().checked, 201);
        assert!(!root.join("elsewhere").exists());
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A run that is the first start on a new engine takes the engine snapshot when it
    /// can; next to a live app it takes none and says so in its result.
    #[test]
    fn an_engine_update_seen_first_by_a_run_is_snapshotted_or_reported() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("asrunen");
        let build = root.join("engine/Contents/Resources/BUILD");
        std::fs::create_dir_all(build.parent().unwrap()).unwrap();
        std::fs::write(&build, b"41\n").unwrap();
        std::fs::write(dir.join("drive_c/tool.exe"), b"MZ").unwrap();
        let run = |joined: bool| {
            let meta = rt.meta(&id).unwrap();
            let on = only("engine");
            let v = rt.auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\tool.exe",
                &[],
                StartSite::Run { joined },
                on,
            );
            // as run_command: a joined run boots no engine and notes none
            if !joined {
                rt.auto_note_start(&id, &meta.dir, on);
            }
            v.unwrap()
        };
        let v = run(false);
        assert_eq!(v["triggers"], json!([]), "{v}");
        std::fs::write(&build, b"42\n").unwrap();
        let v = run(false);
        assert_eq!(v["taken"]["trigger"], json!("engine"), "{v}");
        assert!(
            v["taken"]["reason"]
                .as_str()
                .unwrap()
                .contains("build 41 to 42"),
            "{v}"
        );
        // the next launch has nothing left to do
        let v = launch(&rt, &id, "C:\\tool.exe", only("engine")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        std::fs::write(&build, b"43\n").unwrap();
        let v = run(true);
        assert_eq!(v["triggers"], json!([]), "{v}");
        assert_eq!(v["skipped"], json!(ENGINE_SKIPPED_ON_RUN), "{v}");
        assert_eq!(rt.snapshot_list(&id).unwrap().len(), 1);
        assert_eq!(rt.auto_record(&id).unwrap().engine_build, 42);
        // the change is still seen by the next start that can take the snapshot (no wine.inf)
        let v = launch(&rt, &id, "C:\\tool.exe", only("engine")).unwrap();
        assert_eq!(v["taken"]["trigger"], json!("engine"), "{v}");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A run recognises an installer by its marks, not only by its name (7z2604.exe,
    /// whose manifest says "7-Zip Installer"); a program without marks is not one.
    #[test]
    fn a_run_recognises_an_installer_by_its_marks() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("asrunmk");
        let mut sfx = b"MZ".to_vec();
        sfx.extend_from_slice(&[0u8; 512]);
        sfx.extend_from_slice(b"<description>7-Zip Installer</description>");
        std::fs::write(dir.join("drive_c/7z2604.exe"), &sfx).unwrap();
        std::fs::write(dir.join("drive_c/tool.exe"), b"MZ").unwrap();
        let run = |exe: &str, joined: bool| {
            let meta = rt.meta(&id).unwrap();
            rt.auto_snapshot_at_start(
                &id,
                &meta,
                exe,
                &[],
                StartSite::Run { joined },
                only("installer"),
            )
            .unwrap()
        };
        let v = run("C:\\tool.exe", false);
        assert_eq!(v["triggers"], json!([]), "{v}");
        let v = run("C:\\7z2604.exe", false);
        assert_eq!(v["taken"]["trigger"], json!("installer"), "{v}");
        assert_eq!(v["taken"]["reason"], json!("before 7z2604.exe ran"), "{v}");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// R3: a pre-boot is the first start after an engine update: its engine-only snapshot (as
    /// `preboot_inner` asks it) is taken once, then its command records the engine, and the next
    /// pre-boot or launch has nothing left to do. A joined run in between leaves the change owed.
    #[test]
    fn a_preboot_after_an_engine_update_snapshots_once() {
        let (rt, id, _dir, root) = super::super::tests::test_runtime("aspreboot");
        let build = root.join("engine/Contents/Resources/BUILD");
        std::fs::create_dir_all(build.parent().unwrap()).unwrap();
        std::fs::write(&build, b"41\n").unwrap();
        let cmd = "C:\\windows\\system32\\cmd.exe";
        let preboot = || {
            let meta = rt.meta(&id).unwrap();
            let on = AutoTriggers {
                engine: true,
                ..AutoTriggers::default()
            };
            let v = rt.auto_snapshot_at_start(
                &id,
                &meta,
                cmd,
                &[],
                StartSite::Run { joined: false },
                on,
            );
            rt.auto_note_start(&id, &meta.dir, on);
            v.unwrap()
        };
        assert_eq!(preboot()["triggers"], json!([]));
        std::fs::write(&build, b"42\n").unwrap();
        // a run next to a live app first: no snapshot, nothing recorded
        let meta = rt.meta(&id).unwrap();
        let v = rt
            .auto_snapshot_at_start(&id, &meta, cmd, &[], StartSite::Run { joined: true }, all())
            .unwrap();
        assert_eq!(v["skipped"], json!(ENGINE_SKIPPED_ON_RUN), "{v}");
        assert_eq!(rt.auto_record(&id).unwrap().engine_build, 41);
        let v = preboot();
        assert_eq!(v["taken"]["trigger"], json!("engine"), "{v}");
        assert_eq!(rt.auto_record(&id).unwrap().engine_build, 42);
        assert_eq!(preboot()["triggers"], json!([]));
        let v = launch(&rt, &id, cmd, only("engine")).unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        assert_eq!(rt.snapshot_list(&id).unwrap().len(), 1);
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// install_dependency's own snapshot is the staged installer's and, on the
    /// first start on a new engine, that engine's rollback point, recorded in one update; with
    /// every trigger on, the install's run of that installer then takes no second snapshot and
    /// records the engine.
    #[test]
    fn a_runtime_install_snapshot_covers_the_engine_update() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("asrtinst");
        let build = root.join("engine/Contents/Resources/BUILD");
        std::fs::create_dir_all(build.parent().unwrap()).unwrap();
        std::fs::write(&build, b"41\n").unwrap();
        let staged =
            crate::fetch::staged_dos_path(&crate::fetch::stage_slot(), "VC_redist.x64.exe");
        let host = crate::engine::dos_to_host(&dir, &staged).unwrap();
        std::fs::create_dir_all(host.parent().unwrap()).unwrap();
        // installer marks (an installer manifest): the installer trigger would fire on it
        let mut exe = b"MZ".to_vec();
        exe.extend_from_slice(b"<description>Visual C++ Setup</description>");
        std::fs::write(&host, &exe).unwrap();
        assert!(installer_answer(&dir, &host, &staged, false).unwrap());
        launch(&rt, &id, "C:\\windows\\notepad.exe", all()).unwrap();
        std::fs::write(&build, b"42\n").unwrap();
        let (why, e) = rt.engine_owed(&id, &dir, all()).expect("owed");
        assert!(why.contains("build 41 to 42"), "{why}");
        assert_eq!(rt.engine_owed(&id, &dir, AutoTriggers::default()), None);
        let before = rt.snapshot_list(&id).unwrap().len();
        rt.env_snapshot_kind(&id, &format!("before VC++; {why}"), true)
            .unwrap();
        rt.auto_install_snapped(&id, &staged, Some(e)).unwrap();
        assert_eq!(rt.engine_owed(&id, &dir, all()), None);
        let meta = rt.meta(&id).unwrap();
        let v = rt
            .auto_snapshot_at_start(
                &id,
                &meta,
                &staged,
                &[],
                StartSite::Run { joined: false },
                all(),
            )
            .unwrap();
        assert_eq!(v["triggers"], json!([]), "{v}");
        assert!(v["skipped"].as_str().unwrap().contains("stands"), "{v}");
        rt.auto_note_start(&id, &dir, all());
        assert_eq!(rt.auto_record(&id).unwrap().engine_build, 42);
        assert_eq!(rt.snapshot_list(&id).unwrap().len(), before + 1);
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The installer check, with intel and without (whatever the switch says in
    /// the test's environment): intel's kinds, never an uninstaller; one answer per file version,
    /// asked again when only the ctime says the file changed (same size, its mtime set back); an
    /// unreadable file is not kept.
    #[test]
    fn the_installer_check_by_intel_or_marks_is_kept_per_file_version() {
        let seeds = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/installer_intel");
        let root = std::env::temp_dir().join(format!("vmmate-isinst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let put = |n: &str, seed: &str| {
            let p = root.join(n);
            std::fs::copy(seeds.join(seed), &p).unwrap();
            p
        };
        // intel on
        let nsis = put("tool.exe", "nsis");
        assert_eq!(
            installer_answer(&root, &nsis, "C:\\tool.exe", true),
            Some(true)
        );
        let prog = put("prog.exe", "program");
        assert_eq!(
            installer_answer(&root, &prog, "C:\\prog.exe", true),
            Some(false)
        );
        let unins = put("unins000.exe", "inno-unins");
        assert_eq!(
            installer_answer(&root, &unins, "C:\\unins000.exe", true),
            Some(false)
        );
        // not there, or through a link: no answer, nothing kept
        let missing = root.join("missing.exe");
        assert_eq!(
            installer_answer(&root, &missing, "C:\\missing.exe", true),
            None
        );
        std::os::unix::fs::symlink(&nsis, &missing).unwrap();
        assert_eq!(
            installer_answer(&root, &missing, "C:\\missing.exe", true),
            None
        );
        std::fs::remove_file(&missing).unwrap();
        std::fs::copy(&nsis, &missing).unwrap();
        assert_eq!(
            installer_answer(&root, &missing, "C:\\missing.exe", true),
            Some(true)
        );
        // intel off (the marks), and a change only the ctime shows
        let f = root.join("app.exe");
        let mut sfx = b"MZ".to_vec();
        sfx.extend_from_slice(b"<description>7-Zip Installer</description>");
        let mut plain = b"MZ".to_vec();
        plain.resize(sfx.len(), b' ');
        std::fs::write(&f, &plain).unwrap();
        let mtime = std::fs::metadata(&f).unwrap().modified().unwrap();
        assert_eq!(
            installer_answer(&root, &f, "C:\\app.exe", false),
            Some(false)
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&f, &sfx).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().modified().unwrap(), mtime);
        assert_eq!(
            installer_answer(&root, &f, "C:\\app.exe", false),
            Some(true)
        );
        // the name alone still decides first
        assert!(is_installer(&root, &missing, "C:\\setup.exe", &[]));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn builtin_bytes(body: &[u8]) -> Vec<u8> {
        let mut v = vec![b'M', b'Z'];
        v.resize(0x40, 0);
        v.extend_from_slice(b"Wine builtin DLL\0");
        v.extend_from_slice(body);
        v
    }

    /// A runtime with `InfEngine`, a `wine.inf`, shipped `kernel32.dll`, and one stale win64
    /// environment holding an older `kernel32.dll` and a user document.
    fn inf_update_runtime(tag: &str) -> (Runtime, String, PathBuf, PathBuf, u64) {
        let root = crate::policy::real_path(&std::env::temp_dir())
            .join(format!("vmm-upd-{tag}-{}", new_id()));
        let home = root.join("home");
        let dir = root.join("env");
        let engine_root = root.join("engine");
        let inf = engine_root.join("wine/share/wine/wine.inf");
        std::fs::create_dir_all(inf.parent().unwrap()).unwrap();
        std::fs::write(&inf, b"[Version]\n").unwrap();
        let inf_mtime = std::fs::metadata(&inf)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let build = engine_root.join("Contents/Resources/BUILD");
        std::fs::create_dir_all(build.parent().unwrap()).unwrap();
        std::fs::write(&build, b"42\n").unwrap();
        for arch in ["x86_64-windows", "i386-windows"] {
            let p = engine_root
                .join("wine/lib/wine")
                .join(arch)
                .join("kernel32.dll");
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, builtin_bytes(&[&b"new "[..], arch.as_bytes()].concat())).unwrap();
        }
        std::fs::create_dir_all(home.join("envs")).unwrap();
        std::fs::create_dir_all(dir.join("drive_c/windows/system32")).unwrap();
        std::fs::create_dir_all(dir.join("drive_c/users/me/Documents")).unwrap();
        std::fs::write(
            dir.join("system.reg"),
            b"WINE REGISTRY Version 2\n#arch=win64\n",
        )
        .unwrap();
        std::fs::write(
            dir.join(".update-timestamp"),
            format!("{}\n", inf_mtime - 1000),
        )
        .unwrap();
        std::fs::write(
            dir.join("drive_c/windows/system32/kernel32.dll"),
            builtin_bytes(b"old kernel32"),
        )
        .unwrap();
        std::fs::write(dir.join("drive_c/users/me/Documents/doc.txt"), b"mine").unwrap();
        let id = "00112233445566ff".to_string();
        let meta = json!({"id": id, "engine": "none", "base": "t", "dir": dir, "created_ms": 0,
                          "helper_sha256": "x", "arch": "win64"});
        std::fs::write(home.join(format!("envs/{id}.json")), meta.to_string()).unwrap();
        let rt = Runtime::open(
            home,
            Box::new(super::super::tests::InfEngine(engine_root)),
            Helpers::default(),
        )
        .unwrap();
        (rt, id, dir, root, inf_mtime)
    }

    #[test]
    fn from_value_defaults_to_engine_only_and_honours_explicit_off() {
        assert_eq!(
            AutoTriggers::from_value(None),
            AutoTriggers {
                installer: false,
                engine: true,
                changed: false,
            }
        );
        assert_eq!(AutoTriggers::from_value(Some("0")), AutoTriggers::default());
        assert_eq!(AutoTriggers::from_value(Some("")), AutoTriggers::default());
        assert_eq!(
            AutoTriggers::from_value(Some("1")),
            AutoTriggers {
                installer: true,
                engine: true,
                changed: true,
            }
        );
        assert_eq!(
            AutoTriggers::from_value(Some("installer")),
            AutoTriggers {
                installer: true,
                engine: false,
                changed: false,
            }
        );
    }

    #[test]
    fn update_boot_clears_mark_on_success_and_recover_is_noop() {
        let (rt, id, dir, root, inf_mtime) = inf_update_runtime("ok");
        let meta = rt.meta(&id).unwrap();
        let snap = rt
            .auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
        assert_eq!(snap["taken"]["trigger"], json!("engine"), "{snap}");
        let mark = rt.update_mark(&id).expect("armed");
        assert_eq!(mark.boots, 0);
        assert!(!mark.booting);

        let mut calls = 0u32;
        rt.update_boot_with(&id, &meta, |d| {
            calls += 1;
            std::fs::write(d.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
            std::fs::write(
                d.join("drive_c/windows/system32/kernel32.dll"),
                builtin_bytes(b"renewed kernel32"),
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 1);
        assert!(rt.update_mark(&id).is_none());
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/system32/kernel32.dll")).unwrap(),
            builtin_bytes(b"renewed kernel32")
        );
        // next recover does nothing
        rt.update_recover(&id, &meta).unwrap();
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/system32/kernel32.dll")).unwrap(),
            builtin_bytes(b"renewed kernel32")
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupted_update_and_killed_controller_recover_and_retry() {
        // Case 1: boot closure writes .update-timestamp, truncates kernel32.dll and returns Err.
        let (rt, id, dir, root, inf_mtime) = inf_update_runtime("interrupted");
        let meta = rt.meta(&id).unwrap();
        let snap = rt
            .auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
        let sid = snap["taken"]["id"].as_str().unwrap().to_string();

        let err = rt.update_boot_with(&id, &meta, |d| {
            std::fs::write(d.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
            std::fs::write(d.join("drive_c/windows/system32/kernel32.dll"), b"").unwrap();
            Err(Error::AppUnresponsive("killed mid update".into()))
        });
        assert!(err.is_err());
        let m = rt.update_mark(&id).expect("still marked");
        assert!(m.booting && m.boots == 1, "{m:?}");

        rt.update_recover(&id, &meta).unwrap();
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/system32/kernel32.dll")).unwrap(),
            builtin_bytes(b"old kernel32")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(".update-timestamp")).unwrap(),
            format!("{}\n", inf_mtime - 1000)
        );
        assert_eq!(
            std::fs::read(dir.join("drive_c/users/me/Documents/doc.txt")).unwrap(),
            b"mine"
        );
        let m = rt.update_mark(&id).expect("still armed for retry");
        assert!(!m.booting && m.boots == 1, "{m:?}");
        // no second engine snapshot on the retry
        let again = rt
            .auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
        assert_eq!(again["triggers"], json!([]), "{again}");
        assert!(again.get("taken").is_none(), "{again}");

        rt.update_boot_with(&id, &meta, |d| {
            std::fs::write(d.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
            std::fs::write(
                d.join("drive_c/windows/system32/kernel32.dll"),
                builtin_bytes(b"renewed kernel32"),
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
        assert!(rt.update_mark(&id).is_none());
        let snaps = rt.snapshot_list(&id).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].id, sid);
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);

        // Case 2: killed controller (mark written with booting:true, files damaged, Runtime
        // dropped and a fresh one opened).
        let (rt, id, dir, root, inf_mtime) = inf_update_runtime("killed-ctl");
        let meta = rt.meta(&id).unwrap();
        let snap = rt
            .auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
        let sid = snap["taken"]["id"].as_str().unwrap().to_string();
        rt.write_update_mark(
            &id,
            &UpdateMark {
                engine: [42, inf_mtime],
                snapshot: sid.clone(),
                boots: 1,
                booting: true,
                ..UpdateMark::default()
            },
        )
        .unwrap();
        std::fs::write(dir.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
        std::fs::write(dir.join("drive_c/windows/system32/kernel32.dll"), b"").unwrap();
        drop(rt);

        let rt2 = Runtime::open(
            root.join("home"),
            Box::new(super::super::tests::InfEngine(root.join("engine"))),
            Helpers::default(),
        )
        .unwrap();
        let meta2 = rt2.meta(&id).unwrap();
        rt2.update_recover(&id, &meta2).unwrap();
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/system32/kernel32.dll")).unwrap(),
            builtin_bytes(b"old kernel32")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(".update-timestamp")).unwrap(),
            format!("{}\n", inf_mtime - 1000)
        );
        assert_eq!(
            std::fs::read(dir.join("drive_c/users/me/Documents/doc.txt")).unwrap(),
            b"mine"
        );
        let m = rt2.update_mark(&id).expect("mark re-armed");
        assert!(!m.booting && m.boots == 1, "{m:?}");
        let again = rt2
            .auto_snapshot_at_start(
                &id,
                &meta2,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
        assert_eq!(again["triggers"], json!([]), "{again}");
        rt2.update_boot_with(&id, &meta2, |d| {
            std::fs::write(d.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
            std::fs::write(
                d.join("drive_c/windows/system32/kernel32.dll"),
                builtin_bytes(b"renewed kernel32"),
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
        assert!(rt2.update_mark(&id).is_none());
        let snaps = rt2.snapshot_list(&id).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].id, sid);
        drop(rt2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn user_file_added_or_changed_after_interrupted_update_blocks_recovery() {
        for case in ["added", "changed"] {
            let (rt, id, dir, root, inf_mtime) = inf_update_runtime(case);
            let meta = rt.meta(&id).unwrap();
            rt.auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
            let _ = rt.update_boot_with(&id, &meta, |d| {
                std::fs::write(d.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
                std::fs::write(d.join("drive_c/windows/system32/kernel32.dll"), b"").unwrap();
                Err(Error::AppUnresponsive("killed".into()))
            });
            let added = dir.join("drive_c/users/me/Documents/new.txt");
            let doc = dir.join("drive_c/users/me/Documents/doc.txt");
            if case == "added" {
                std::fs::write(&added, b"created later").unwrap();
            } else {
                std::fs::write(&doc, b"edited after interrupted update").unwrap();
            }
            rt.update_recover(&id, &meta).unwrap();
            let m = rt.update_mark(&id).expect("re-armed after mend");
            assert!(!m.booting && m.mended, "{case}: {m:?}");
            // nothing restored: user's file stays intact, and truncated kernel32 was mended
            assert_eq!(
                std::fs::read(dir.join("drive_c/windows/system32/kernel32.dll")).unwrap(),
                builtin_bytes(b"new x86_64-windows")
            );
            assert!(!dir.join(".update-timestamp").exists(), "{case}");
            if case == "added" {
                assert_eq!(std::fs::read(&added).unwrap(), b"created later");
            } else {
                assert_eq!(
                    std::fs::read(&doc).unwrap(),
                    b"edited after interrupted update"
                );
            }
            drop(rt);
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn three_failed_update_boots_give_up_on_the_fourth() {
        let (rt, id, dir, root, inf_mtime) = inf_update_runtime("giveup");
        let meta = rt.meta(&id).unwrap();
        rt.auto_snapshot_at_start(
            &id,
            &meta,
            "C:\\game.exe",
            &[],
            StartSite::Launch,
            only("engine"),
        )
        .unwrap();
        for attempt in 1..=crate::baserefresh::MAX_TRIES {
            let r = rt.update_boot_with(&id, &meta, |_| Err(Error::AppUnresponsive("boom".into())));
            assert!(r.is_err());
            assert_eq!(rt.update_mark(&id).unwrap().boots, attempt);
            rt.update_recover(&id, &meta).unwrap();
            let m = rt.update_mark(&id).unwrap();
            assert!(!m.booting && m.boots == attempt, "{m:?}");
        }
        // Fourth try: Err, closure not called, mark switches to repair.
        let mut called = false;
        let fourth = rt.update_boot_with(&id, &meta, |_| {
            called = true;
            Ok(())
        });
        assert!(
            matches!(&fourth, Err(Error::AppUnresponsive(m)) if m.contains("after 3 tries") && m.contains("Open it once more to repair it.")),
            "{fourth:?}"
        );
        assert!(!called);
        let m = rt.update_mark(&id).expect("mark stays with repair");
        assert!(m.repair, "{m:?}");

        // Fifth try: Ok through repair only, closure not called, timestamp is the engine's, mark gone.
        rt.update_boot_with(&id, &meta, |_| {
            called = true;
            Ok(())
        })
        .unwrap();
        assert!(!called);
        assert!(rt.update_mark(&id).is_none());
        assert_eq!(
            std::fs::read_to_string(dir.join(".update-timestamp")).unwrap(),
            format!("{inf_mtime}\r\n")
        );
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/system32/kernel32.dll")).unwrap(),
            builtin_bytes(b"new x86_64-windows")
        );
        assert_eq!(
            rt.take_update_note(&id).as_deref(),
            Some(REPAIRED_UPDATE_NOTE)
        );
        assert!(rt.take_update_note(&id).is_none());
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn env_restore_clears_update_mark_and_resets_engine_snapped() {
        let (rt, id, _dir, root, _inf_mtime) = inf_update_runtime("restore-clears");
        let meta = rt.meta(&id).unwrap();
        let snap = rt
            .auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
        let s1 = snap["taken"]["id"].as_str().unwrap().to_string();
        let before_mark = rt.update_mark(&id).expect("armed");
        assert_ne!(rt.auto_record(&id).unwrap().engine_snapped, [0, 0]);

        // A failed restore keeps the update mark intact.
        FAIL_SWAP.with(|f| f.set(true));
        let failed = rt.env_restore(&id, &s1);
        FAIL_SWAP.with(|f| f.set(false));
        assert!(failed.is_err(), "{failed:?}");
        assert_eq!(rt.update_mark(&id), Some(before_mark));
        assert_ne!(rt.auto_record(&id).unwrap().engine_snapped, [0, 0]);

        rt.env_restore(&id, &s1).unwrap();
        assert!(rt.update_mark(&id).is_none());
        assert_eq!(rt.auto_record(&id).unwrap().engine_snapped, [0, 0]);

        let snap2 = rt
            .auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
        let s2 = snap2["taken"]["id"].as_str().unwrap().to_string();
        assert_eq!(snap2["taken"]["trigger"], json!("engine"), "{snap2}");
        assert_ne!(s2, s1);
        assert_eq!(rt.update_mark(&id).unwrap().snapshot, s2);
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn update_boot_fails_and_stays_booting_when_system_dll_is_lost() {
        let (rt, id, _dir, root, inf_mtime) = inf_update_runtime("lost-dll");
        let meta = rt.meta(&id).unwrap();
        rt.auto_snapshot_at_start(
            &id,
            &meta,
            "C:\\game.exe",
            &[],
            StartSite::Launch,
            only("engine"),
        )
        .unwrap();
        let r = rt.update_boot_with(&id, &meta, |d| {
            std::fs::write(d.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
            std::fs::remove_file(d.join("drive_c/windows/system32/kernel32.dll")).unwrap();
            Ok(())
        });
        assert!(
            matches!(&r, Err(Error::HashMismatch(m)) if m.contains("kernel32.dll")),
            "{r:?}"
        );
        let m = rt.update_mark(&id).expect("stays marked booting");
        assert!(m.booting && m.boots == 1, "{m:?}");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_report_hides_quiet_default_on_and_keeps_explicit_or_notable() {
        assert_eq!(auto_report_for(None, false), None);
        assert_eq!(auto_report_for(None, true), None);

        let quiet = json!({"triggers": [], "ms": 0.4});
        assert_eq!(auto_report_for(Some(quiet.clone()), false), None);
        assert_eq!(auto_report_for(Some(quiet.clone()), true), Some(quiet));

        let steam_skip =
            json!({"triggers": [], "skipped": "the Steam sign-in environment", "ms": 0.1});
        assert_eq!(auto_report_for(Some(steam_skip.clone()), false), None);
        assert_eq!(
            auto_report_for(Some(steam_skip.clone()), true),
            Some(steam_skip)
        );

        let taken = json!({"triggers": ["engine"], "taken": {"id": "0123456789abcdef"}});
        assert_eq!(auto_report_for(Some(taken.clone()), false), Some(taken));

        let err = json!({"triggers": [], "error": "disk full"});
        assert_eq!(auto_report_for(Some(err.clone()), false), Some(err));

        let rec_err = json!({"triggers": [], "record_error": "locked"});
        assert_eq!(auto_report_for(Some(rec_err.clone()), false), Some(rec_err));

        let skipped_run = json!({"triggers": [], "skipped": ENGINE_SKIPPED_ON_RUN});
        assert_eq!(
            auto_report_for(Some(skipped_run.clone()), false),
            Some(skipped_run)
        );
    }

    #[test]
    fn rotation_never_prunes_snapshot_named_by_update_mark() {
        AUTO_ON.with(|a| a.set(Some(false)));
        let (rt, id, _dir, root, _inf_mtime) = inf_update_runtime("rot-keep");
        let meta = rt.meta(&id).unwrap();
        let snap = rt
            .auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
        let sid = snap["taken"]["id"].as_str().unwrap().to_string();
        assert_eq!(rt.update_mark(&id).unwrap().snapshot, sid);

        for _ in 0..KEEP + 2 {
            rt.env_snapshot_kind(&id, "before dep", true).unwrap();
        }
        let ids: Vec<String> = rt
            .snapshot_list(&id)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert!(ids.contains(&sid), "update.json snapshot kept: {ids:?}");

        rt.clear_update_mark(&id);
        rt.env_snapshot_kind(&id, "before dep", true).unwrap();
        let ids: Vec<String> = rt
            .snapshot_list(&id)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert!(!ids.contains(&sid), "pruned once mark is gone: {ids:?}");

        AUTO_ON.with(|a| a.set(None));
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A server that shuts down holds its lock but takes no client: a change must not start a new
    /// one that would update the Windows files, and the crash watcher reads no windows (a fault at
    /// exit stays silent).
    #[test]
    fn a_server_that_shuts_down_is_not_a_running_environment() {
        use crate::srvdir::tests::{hold_lock, reap};

        let (rt, id, dir, root, _) = inf_update_runtime("helper-closing");
        let server_dir = crate::env::ensure_server_dir(&dir).unwrap();
        std::fs::write(server_dir.join("lock"), b"").unwrap();
        let holder = hold_lock(&server_dir.join("lock"));
        // its socket file stays until it has exited, and nobody listens on it
        drop(std::os::unix::net::UnixListener::bind(server_dir.join("socket")).unwrap());
        assert!(prefix_is_running(&dir));

        let r = rt.helper(&id, &["click".into()]);
        assert!(
            matches!(&r, Err(Error::Busy(m)) if m.contains("being updated")),
            "{r:?}"
        );
        let limit = WindowsLimit {
            wait: HELPER_TIMEOUT,
            idle_only: false,
        };
        assert_eq!(rt.crash_windows(&id, limit), Some(json!([])));

        reap(holder);
        let _ = std::fs::remove_dir_all(&server_dir);
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn helper_within_refuses_stale_or_marked_environment() {
        let (rt, id, dir, root, inf_mtime) = inf_update_runtime("helper-busy");
        let expected =
            format!("environment {id}: its Windows files are being updated; start its app first");

        // Stale prefix, not running, no update mark: a change -> Busy; a look at a stopped
        // environment is refused before that (`refuse_if_stopped`).
        let look = |why: &str| {
            let r = rt.helper(&id, &["windows".into()]);
            assert!(matches!(&r, Err(Error::NotRunning(_))), "{why}: {r:?}");
        };
        let r = rt.helper(&id, &["click".into()]);
        assert!(matches!(&r, Err(Error::Busy(m)) if m == &expected), "{r:?}");
        look("stale");

        // Up-to-date prefix, but update.json is present -> still Busy.
        std::fs::write(dir.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
        rt.write_update_mark(
            &id,
            &UpdateMark {
                engine: [42, inf_mtime],
                snapshot: "00112233445566aa".into(),
                boots: 0,
                booting: false,
                ..UpdateMark::default()
            },
        )
        .unwrap();
        look("marked");
        let r = rt.helper(&id, &["click".into()]);
        assert!(
            matches!(&r, Err(Error::Busy(m)) if m == &expected),
            "marked: {r:?}"
        );
        // Marked and running (its update boots): a look -> Busy too.
        let server_dir = crate::env::ensure_server_dir(&dir).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(server_dir.join("socket")).unwrap();
        let r = rt.helper(&id, &["windows".into()]);
        assert!(
            matches!(&r, Err(Error::Busy(m)) if m == &expected),
            "marked, running: {r:?}"
        );

        // Neither stale nor marked -> passes the refusal (idle_only returns HelperFailed without
        // starting an engine).
        rt.clear_update_mark(&id);
        let r = rt.helper_within(&id, HELPER_DOS, &["windows".into()], HELPER_TIMEOUT, true);
        assert!(matches!(&r, Err(Error::HelperFailed(_))), "{r:?}");

        drop(listener);
        let _ = std::fs::remove_dir_all(&server_dir);
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn r1_repair_mends_wine_files_keeps_user_and_native_files_and_sets_note_once() {
        let (rt, id, dir, root, inf_mtime) = inf_update_runtime("r1-mend");
        // Add iexplore.exe to wine.inf + engine + prefix, plus a >0x60-byte native DLL in system32.
        let inf = root.join("engine/wine/share/wine/wine.inf");
        let inf_mtime_orig = std::fs::metadata(&inf).unwrap().modified().unwrap();
        std::fs::write(
            &inf,
            b"[Version]\n[FakeDlls]\n16422,Internet Explorer,iexplore.exe\n",
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&inf)
            .unwrap()
            .set_modified(inf_mtime_orig)
            .unwrap();
        let ie_engine = builtin_bytes(b"new x86_64 iexplore");
        std::fs::write(
            root.join("engine/wine/lib/wine/x86_64-windows/iexplore.exe"),
            &ie_engine,
        )
        .unwrap();
        let ie_prefix = dir.join("drive_c/Program Files/Internet Explorer/iexplore.exe");
        std::fs::create_dir_all(ie_prefix.parent().unwrap()).unwrap();
        std::fs::write(&ie_prefix, builtin_bytes(b"old iexplore")).unwrap();
        let mut native_dll = vec![b'M', b'Z'];
        native_dll.resize(0x80, b'N');
        let native_path = dir.join("drive_c/windows/system32/user_native.dll");
        std::fs::write(&native_path, &native_dll).unwrap();

        let meta = rt.meta(&id).unwrap();
        let snap = rt
            .auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
        let old_sid = snap["taken"]["id"].as_str().unwrap().to_string();

        // Interrupted boot truncates kernel32.dll and iexplore.exe and writes .update-timestamp.
        let _ = rt.update_boot_with(&id, &meta, |d| {
            std::fs::write(d.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
            std::fs::write(d.join("drive_c/windows/system32/kernel32.dll"), b"").unwrap();
            std::fs::write(
                d.join("drive_c/Program Files/Internet Explorer/iexplore.exe"),
                b"",
            )
            .unwrap();
            Err(Error::AppUnresponsive("killed".into()))
        });
        // User file added after the interrupted update -> rollback refused, repair runs.
        let added = dir.join("drive_c/users/me/Documents/added.txt");
        std::fs::write(&added, b"kept").unwrap();

        rt.update_recover(&id, &meta).unwrap();
        assert_eq!(std::fs::read(&added).unwrap(), b"kept");
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/system32/kernel32.dll")).unwrap(),
            builtin_bytes(b"new x86_64-windows")
        );
        assert_eq!(std::fs::read(&ie_prefix).unwrap(), ie_engine);
        assert_eq!(std::fs::read(&native_path).unwrap(), native_dll);
        assert!(!dir.join(".update-timestamp").exists());
        let m = rt.update_mark(&id).expect("new mark armed");
        assert!(!m.booting && m.mended && m.snapshot != old_sid, "{m:?}");
        // Note is NOT set until the update finishes.
        assert!(rt.take_update_note(&id).is_none());

        // Good boot finishes the update -> mark gone, note set once.
        rt.update_boot_with(&id, &meta, |d| {
            std::fs::write(d.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
            Ok(())
        })
        .unwrap();
        assert!(rt.update_mark(&id).is_none());
        assert_eq!(
            rt.take_update_note(&id).as_deref(),
            Some(MENDED_UPDATE_NOTE)
        );
        assert!(rt.take_update_note(&id).is_none());

        // Snapshot gone -> short file mended, mark re-armed.
        std::fs::write(dir.join("drive_c/windows/system32/kernel32.dll"), b"").unwrap();
        std::fs::write(dir.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
        rt.write_update_mark(
            &id,
            &UpdateMark {
                engine: [42, inf_mtime],
                snapshot: "deadbeefdeadbeef".into(),
                boots: 1,
                booting: true,
                ..UpdateMark::default()
            },
        )
        .unwrap();
        rt.update_recover(&id, &meta).unwrap();
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/system32/kernel32.dll")).unwrap(),
            builtin_bytes(b"new x86_64-windows")
        );
        assert!(!dir.join(".update-timestamp").exists());
        let m = rt.update_mark(&id).expect("re-armed after missing snap");
        assert!(
            !m.booting && m.mended && m.snapshot != "deadbeefdeadbeef",
            "{m:?}"
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Expired snapshots leave the list at once and their files go on a thread, with what an
    /// earlier removal cut short left; no start does it before its program runs.
    #[test]
    fn expiry_deletes_in_the_background_and_sweeps_leftovers() {
        let (rt, id, _dir, root) = super::super::tests::test_runtime("expire");
        let mut ids = vec![];
        for t in [TRIGGER_ENGINE, TRIGGER_UNDO, TRIGGER_INSTALLER] {
            let v = rt.snapshot_take(&id, "before x", true, Some(t)).unwrap();
            let sid = v["snapshot"]["id"].as_str().unwrap().to_string();
            let f = rt.snapshots_root(&id).join(&sid).join("snapshot.json");
            let mut m: Value = serde_json::from_slice(&std::fs::read(&f).unwrap()).unwrap();
            m["created"] = json!(unix_secs() - ENGINE_SNAP_MAX_AGE_S - 60);
            std::fs::write(&f, m.to_string()).unwrap();
            ids.push(sid);
        }
        let stray = rt.snapshots_root(&id).join(format!("{DELETING}old"));
        std::fs::create_dir_all(stray.join("prefix")).unwrap();
        let meta = rt.meta(&id).unwrap();
        rt.update_recover(&id, &meta).unwrap();
        assert_eq!(rt.snapshot_list(&id).unwrap().len(), 3);
        rt.expire_engine_snapshots(&id);
        let left = rt.snapshot_list(&id).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, ids[2]);
        let snaps = rt.snapshots_root(&id);
        drop(rt); // joins the thread
        let names: Vec<String> = std::fs::read_dir(&snaps)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(DELETING))
            .collect();
        assert!(names.is_empty(), "{names:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A repair that keeps failing: tried at each start, and from the third failure on the text
    /// names the snapshot, its date and the command.
    #[test]
    fn a_repair_that_keeps_failing_names_the_way_back() {
        let (rt, id, dir, root, _inf_mtime) = inf_update_runtime("lockout");
        let meta = rt.meta(&id).unwrap();
        let snap = rt
            .auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
        let sid = snap["taken"]["id"].as_str().unwrap().to_string();
        std::fs::create_dir_all(root.join("home/apps")).unwrap();
        std::fs::write(
            root.join("home/apps/apps.json"),
            json!({"apps": [{"id": "g-0", "name": "G", "env": id, "exe": "C:\\game.exe"}]})
                .to_string(),
        )
        .unwrap();
        let mut m = rt.update_mark(&id).unwrap();
        m.boots = crate::baserefresh::MAX_TRIES;
        m.repair = true;
        rt.write_update_mark(&id, &m).unwrap();
        // a folder in the timestamp's place: it can't be replaced
        std::fs::remove_file(dir.join(".update-timestamp")).unwrap();
        std::fs::create_dir_all(dir.join(".update-timestamp/x")).unwrap();
        for n in 1..=4u32 {
            let e = rt.update_boot_with(&id, &meta, |_| Ok(())).unwrap_err();
            let text = e.to_string();
            assert!(is_update_failure(&e), "{text}");
            assert_eq!(rt.update_mark(&id).unwrap().repair_fails, n);
            let named = text.contains(&format!("{} apps rollback g-0 --to {sid}", own_command()))
                && text.contains(&local_time(unix_secs())[..10]);
            assert_eq!(named, n >= 3, "{n}: {text}");
            assert_eq!(text.contains("Open it again"), n < 3, "{n}: {text}");
            let shown = text.split(" Cause: ").next().unwrap();
            assert!(shown.len() < 500, "{shown}");
        }
        // that way back works, and the count starts again
        rt.env_undo(&id, &sid).unwrap();
        assert!(rt.update_mark(&id).is_none());
        assert!(dir.join(".update-timestamp").is_file());
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Undos in a row to different snapshots: the first copy, the person's work, stays.
    #[test]
    fn the_first_undo_copy_outlives_later_undos() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("undo-first");
        let file = dir.join("drive_c/a.txt");
        let mut points = vec![];
        for n in 0..2 {
            std::fs::write(&file, format!("old {n}")).unwrap();
            let v = rt.env_snapshot(&id, "mine").unwrap();
            points.push(v["snapshot"]["id"].as_str().unwrap().to_string());
        }
        std::fs::write(&file, b"my work").unwrap();
        let first = rt.env_undo(&id, &points[0]).unwrap()["kept_copy"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        for n in 1..=KEEP + 2 {
            rt.env_undo(&id, &points[n % 2]).unwrap();
        }
        let copies = rt.snapshot_list(&id).unwrap();
        assert_eq!(
            copies.iter().filter(|s| s.undo_copy()).count(),
            KEEP + 1,
            "{copies:?}"
        );
        rt.env_undo(&id, &first).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"my work");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The copy an undo keeps of a half-done update is due for the update again.
    #[test]
    fn an_undo_copy_of_a_half_done_update_is_not_taken_for_finished() {
        let (rt, id, _dir, root, inf_mtime) = inf_update_runtime("undo-half");
        let meta = rt.meta(&id).unwrap();
        let snap = rt
            .auto_snapshot_at_start(
                &id,
                &meta,
                "C:\\game.exe",
                &[],
                StartSite::Launch,
                only("engine"),
            )
            .unwrap();
        let sid = snap["taken"]["id"].as_str().unwrap().to_string();
        let _ = rt.update_boot_with(&id, &meta, |d| {
            std::fs::write(d.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
            std::fs::write(d.join("drive_c/windows/system32/kernel32.dll"), b"").unwrap();
            Err(Error::AppUnresponsive("killed".into()))
        });
        let v = rt.env_undo(&id, &sid).unwrap();
        let copy = rt
            .snapshots_root(&id)
            .join(v["kept_copy"]["id"].as_str().unwrap())
            .join("prefix");
        assert!(!copy.join(".update-timestamp").exists());
        assert_eq!(
            std::fs::read(copy.join("drive_c/windows/system32/kernel32.dll")).unwrap(),
            builtin_bytes(b"new x86_64-windows")
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn r2_engine_snapshot_expiry_decision() {
        let now = 2_000_000_000u64;
        let mk = |id: &str, created: u64, trigger: Option<&str>, auto: bool| SnapMeta {
            id: id.into(),
            env: "e".into(),
            created,
            seq: 1,
            reason: "before the engine update".into(),
            base: "b".into(),
            auto,
            trigger: trigger.map(str::to_string),
        };
        // 6 d 23 h -> kept
        let s_young = mk(
            "0000000000000001",
            now - (6 * 86_400 + 23 * 3600),
            Some(TRIGGER_ENGINE),
            true,
        );
        assert!(!engine_snapshot_expired(&s_young, None, 0, now));
        // 7 d 1 h -> deleted
        let s_old = mk(
            "0000000000000002",
            now - (7 * 86_400 + 3600),
            Some(TRIGGER_ENGINE),
            true,
        );
        assert!(engine_snapshot_expired(&s_old, None, 0, now));
        assert!(engine_snapshot_expired(
            &s_old,
            None,
            now - (7 * 86_400 + 3600),
            now
        ));
        // future stamp -> kept
        let s_future = mk("0000000000000003", now + 3600, Some(TRIGGER_ENGINE), true);
        assert!(!engine_snapshot_expired(&s_future, None, 0, now));
        assert!(!engine_snapshot_expired(&s_old, None, now + 3600, now));
        // late update_done keeps it
        assert!(!engine_snapshot_expired(
            &s_old,
            None,
            now - 3 * 86_400,
            now
        ));
        // marked kept
        assert!(!engine_snapshot_expired(
            &s_old,
            Some("0000000000000002"),
            0,
            now
        ));
        // non-engine snapshots never expire here
        let s_inst = mk(
            "0000000000000004",
            now - 30 * 86_400,
            Some(TRIGGER_INSTALLER),
            true,
        );
        assert!(!engine_snapshot_expired(&s_inst, None, 0, now));
        let s_manual = mk(
            "0000000000000005",
            now - 30 * 86_400,
            Some(TRIGGER_ENGINE),
            false,
        );
        assert!(!engine_snapshot_expired(&s_manual, None, 0, now));
    }

    #[test]
    fn r2_app_rollback_skips_engine_snapshot_unless_named_and_max_total_exempts_engine() {
        let (rt, id, dir, root) = super::super::tests::test_runtime("r2rb");
        std::fs::write(dir.join("drive_c/a.txt"), b"v0").unwrap();
        let eng = rt
            .snapshot_take(&id, "before the engine update", true, Some(TRIGGER_ENGINE))
            .unwrap()["snapshot"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        // Only an engine snapshot -> default app_rollback returns NotFound explaining why.
        let err = rt.app_rollback(&id, None).unwrap_err();
        assert!(
            matches!(&err, Error::NotFound(m) if m.contains("engine update") && m.contains("named")),
            "{err:?}"
        );
        // Named engine snapshot works.
        std::fs::write(dir.join("drive_c/a.txt"), b"v1").unwrap();
        let r = rt.app_rollback(&id, Some(&eng)).unwrap();
        assert_eq!(r["rolled_back_to"]["id"], json!(eng));
        assert_eq!(std::fs::read(dir.join("drive_c/a.txt")).unwrap(), b"v0");

        // Older installer snapshot + newer engine snapshot -> refused, both listed with dates.
        let inst = rt
            .snapshot_take(&id, "before setup.exe ran", true, Some(TRIGGER_INSTALLER))
            .unwrap()["snapshot"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        std::fs::write(dir.join("drive_c/a.txt"), b"v2").unwrap();
        let eng2 = rt
            .snapshot_take(
                &id,
                "before the engine update 2",
                true,
                Some(TRIGGER_ENGINE),
            )
            .unwrap()["snapshot"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let e = rt.app_rollback(&id, None).unwrap_err();
        let Error::InvalidArgument(m) = &e else {
            panic!("{e:?}");
        };
        let date = local_time(unix_secs());
        assert!(
            m.contains(&inst) && m.contains(&eng2) && !m.contains(&eng) && m.contains(&date[..10]),
            "{m}"
        );
        assert_eq!(std::fs::read(dir.join("drive_c/a.txt")).unwrap(), b"v2");
        let r = rt.app_rollback(&id, Some(&inst)).unwrap();
        assert_eq!(r["rolled_back_to"]["id"], json!(inst));
        assert_eq!(std::fs::read(dir.join("drive_c/a.txt")).unwrap(), b"v0");
        // what the undo replaced is kept, is no default target, and can be put back
        let copy = r["kept_copy"]["id"].as_str().unwrap().to_string();
        assert_eq!(r["kept_copy"]["trigger"], json!(TRIGGER_UNDO));
        assert!(rt.app_rollback(&id, None).is_err());
        rt.app_rollback(&id, Some(&copy)).unwrap();
        assert_eq!(std::fs::read(dir.join("drive_c/a.txt")).unwrap(), b"v2");
        // copies rotate among themselves and never push out the target or a rollback point
        for _ in 0..KEEP + 1 {
            rt.env_undo(&id, &copy).unwrap();
        }
        let left = rt.snapshot_list(&id).unwrap();
        for s in [&copy, &inst, &eng2] {
            assert!(left.iter().any(|x| &x.id == s), "{s} {left:?}");
        }
        assert!(left.iter().filter(|s| s.undo_copy()).count() <= KEEP + 2);
        let others: Vec<&str> = r["other_rollback_points"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["id"].as_str())
            .collect();
        assert!(others.contains(&eng2.as_str()), "{others:?}");

        // MAX_TOTAL exemption: clear this env's snapshots so same_kind == 0 < KEEP, and fill
        // another environment with MAX_TOTAL snapshot records.
        rt.forget_snapshots(&id);
        let other_env = "abcdef0123456789";
        let other_root = rt.snapshots_root(other_env);
        for i in 0..MAX_TOTAL {
            let sid = format!("{i:016x}");
            let d = other_root.join(&sid);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("snapshot.json"),
                json!({
                    "id": sid,
                    "env": other_env,
                    "created": 1,
                    "seq": i + 1,
                    "reason": "mine",
                    "base": "t",
                    "auto": false
                })
                .to_string(),
            )
            .unwrap();
        }
        assert!(matches!(
            rt.snapshot_take(&id, "before dep", true, None),
            Err(Error::DiskQuota(_))
        ));
        assert!(
            rt.snapshot_take(&id, "before engine", true, Some(TRIGGER_ENGINE))
                .is_ok()
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn r3_cancel_during_boot_closure_restores_and_does_not_count_boot() {
        let (rt, id, dir, root, inf_mtime) = inf_update_runtime("r3-cancel");
        let meta = rt.meta(&id).unwrap();
        rt.auto_snapshot_at_start(
            &id,
            &meta,
            "C:\\game.exe",
            &[],
            StartSite::Launch,
            only("engine"),
        )
        .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let res = std::thread::scope(|s| {
            let rt_ref = &rt;
            let id_ref = &id;
            let h = s.spawn(move || {
                rx.recv().unwrap();
                // Cancelling for another exe does not touch this update.
                let other = rt_ref.runtime_cancel(id_ref, "C:\\other.exe").unwrap();
                assert_eq!(other["cancelled"], json!(false));
                let mine = rt_ref.runtime_cancel(id_ref, "C:\\GAME.EXE").unwrap();
                assert_eq!(mine["cancelled"], json!(true));
            });
            let r = rt.update_boot_for(&id, &meta, "C:\\game.exe", |d| {
                std::fs::write(d.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
                std::fs::write(d.join("drive_c/windows/system32/kernel32.dll"), b"").unwrap();
                tx.send(()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    if lk(&rt.updates)
                        .get(&id)
                        .is_some_and(|u| u.cancel.load(Ordering::SeqCst))
                    {
                        return Err(Error::AppUnresponsive("stopped".into()));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(())
            });
            h.join().unwrap();
            r
        });
        assert!(
            matches!(&res, Err(Error::Cancelled(m)) if m == "the update of its Windows files was stopped"),
            "{res:?}"
        );
        // Snapshot put back and boot not counted.
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/system32/kernel32.dll")).unwrap(),
            builtin_bytes(b"old kernel32")
        );
        let m = rt.update_mark(&id).expect("still armed");
        assert!(!m.booting && m.boots == 0, "{m:?}");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Stop while Wine writes its last files: the boot ends well, yet the update is put back and
    /// repeated, and a cancel that comes after an update has ended reaches nothing.
    #[test]
    fn r3_cancel_of_a_boot_that_ended_well_still_goes_back() {
        let (rt, id, dir, root, inf_mtime) = inf_update_runtime("r3-late");
        let meta = rt.meta(&id).unwrap();
        rt.auto_snapshot_at_start(
            &id,
            &meta,
            "C:\\game.exe",
            &[],
            StartSite::Launch,
            only("engine"),
        )
        .unwrap();
        let mut run = None;
        let res = rt.update_boot_for(&id, &meta, "C:\\game.exe", |d| {
            std::fs::write(d.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
            run = rt.update_cancel_begin(&id);
            Ok(())
        });
        assert!(res.as_ref().is_err_and(is_update_failure), "{res:?}");
        assert!(matches!(res, Err(Error::Cancelled(_))));
        assert!(!dir.join(".update-timestamp").exists() || rt.stale_boot_needed(&dir));
        let m = rt.update_mark(&id).expect("still armed");
        assert!(!m.booting && m.boots == 0, "{m:?}");
        assert!(rt.update_cancel_begin(&id).is_none());
        rt.update_cancel_finish(&id, &run.unwrap());
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn r3_explain_sets_windows_update_when_due_and_r7_base_snapshot_refuses_marked() {
        let (rt, id, dir, root, inf_mtime) = inf_update_runtime("r3-r7");
        std::fs::write(dir.join("drive_c/game.exe"), b"MZ").unwrap();
        assert!(rt.windows_update_due(&id));
        let exp = crate::profile::explain(&rt, &id, "C:\\game.exe").unwrap();
        assert_eq!(exp["windows_update"], json!(true), "{exp}");

        // Up-to-date and unmarked -> windows_update absent.
        std::fs::write(dir.join(".update-timestamp"), format!("{inf_mtime}\n")).unwrap();
        assert!(!rt.windows_update_due(&id));
        let exp = crate::profile::explain(&rt, &id, "C:\\game.exe").unwrap();
        assert!(exp.get("windows_update").is_none(), "{exp}");

        // Up-to-date but marked -> windows_update true, and base_snapshot_with returns Busy.
        rt.write_update_mark(
            &id,
            &UpdateMark {
                engine: [42, inf_mtime],
                snapshot: "00112233445566aa".into(),
                boots: 0,
                booting: false,
                ..UpdateMark::default()
            },
        )
        .unwrap();
        assert!(rt.windows_update_due(&id));
        let exp = crate::profile::explain(&rt, &id, "C:\\game.exe").unwrap();
        assert_eq!(exp["windows_update"], json!(true), "{exp}");

        let r7 = rt.base_snapshot_with(&id, "newbase", false, false);
        assert!(
            matches!(&r7, Err(Error::Busy(m))
            if m == &format!(
                "environment {id}: its Windows files are only partly updated; open an app in it once to finish, then make the base"
            )),
            "{r7:?}"
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }
}
