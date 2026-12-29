//! The broker (docs/designs/file-dialogs.md): it reads the guest's requests from the mailbox,
//! shows the panel, checks each pick, puts a copy of it in the environment, and writes changes
//! back through the descriptor the panel's process opened. Generic over [`Panel`] and driven by
//! the caller's clock, so the whole flow runs in crate tests with injected homes.

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use vmmate_filewire::{self as wire, Kind, Request, Response};

use super::panel::{Panel, Pick, Shown};
use super::rules::{self, Limiter};
use super::store::{self, FileGrant};
use crate::grants::{Asker, Checked, Homes, Store, check_rules, describe};
use crate::guestfs;

/// Most requests one poll serves (the rest wait for the next).
const REQUESTS_PER_POLL: usize = 4;
/// Most mailbox entries one poll reads.
const MAILBOX_SCAN: usize = 512;
/// Mailbox files the guest left behind (a dialog whose app died) go after this.
const LEFTOVER_AGE: Duration = Duration::from_secs(600);
/// Refused picks in one dialog before it ends as a cancel.
const MAX_ROUNDS: usize = 3;
/// A changed copy is written back once it has not changed for this long.
pub const DEBOUNCE: Duration = Duration::from_secs(2);
/// Free space a write-back leaves on the Mac volume.
const SPACE_MARGIN: u64 = 256 << 20;
/// Largest file written back (a guest can make its copy sparse and huge at no cost; the Mac
/// volume would get real bytes).
const MAX_WRITE_BACK: u64 = 8 << 30;
/// A request older than this when the broker reaches it: the guest has stopped waiting for the
/// ack (it waits ACK_WAIT_MS) and shows Wine's dialog, so no panel may follow.
const STALE_REQUEST: Duration = Duration::from_millis(wire::ACK_WAIT_MS as u64 - 500);
const CHUNK: usize = 1 << 20;

/// What the broker serves.
pub struct Config {
    pub env_id: String,
    /// Canonical.
    pub env_dir: PathBuf,
    pub homes: Homes,
    pub store: Store,
    pub log: Option<PathBuf>,
    /// The broker's own folder for new clones (outside every sandbox: the guest cannot reach a
    /// clone before it is settled and renamed into place).
    pub stage: PathBuf,
}

/// Size, modification and change time of a file (a rename or chmod changes the last).
type FileState = (u64, i64, i64, i64, i64);

/// One picked file this broker holds.
struct Live {
    id: String,
    fd: OwnedFd,
    writable: bool,
    save: bool,
    mac_path: PathBuf,
    mac_state: FileState,
    /// The copy, below the environment.
    copy: PathBuf,
    windows_path: String,
    /// The copy as delivered or last written back (None: not there yet, a Save).
    seen: Option<FileState>,
    /// A change not yet written back, and when the copy was first seen in that state.
    pending: Option<(FileState, Instant)>,
    /// The person agreed to write this Open pick back.
    agreed: bool,
    /// No more write-backs (the person said no, or the Mac file changed under it).
    stopped: bool,
    /// The panel's process made this Mac file (a new Save target): it goes again if it is still
    /// empty when the broker stops.
    created: bool,
}

pub struct Broker<P: Panel> {
    cfg: Config,
    panel: P,
    live: Vec<Live>,
    limiter: Limiter,
    tainted: bool,
    /// The environment directory as the broker started (a reset or restore puts another one
    /// at the same path: nothing is written back from that one).
    env_identity: Option<(u64, u64)>,
    /// The broker is stopping (its last write-back): no alert may start a panel helper now, so
    /// what would ask or alert is logged and the change stays in Windows.
    stopping: bool,
    /// The request being served from the mailbox: its ack file is the guest's wait.
    waiting: Option<String>,
}

fn fstat(fd: i32) -> Option<libc::stat> {
    // SAFETY: a zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: st is a valid out pointer; a bad fd is an error return.
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some(st)
}

fn state_of(st: &libc::stat) -> FileState {
    (
        st.st_size as u64,
        st.st_mtime,
        st.st_mtime_nsec,
        st.st_ctime,
        st.st_ctime_nsec,
    )
}

/// Device and inode of a path itself (not followed).
fn identity(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(p)
        .ok()
        .map(|m| (m.dev(), m.ino()))
}

/// Why a write-back did not finish.
enum WriteBack {
    /// The copy is not the one the debounce saw (it changed, grew, or went): try at the next tick.
    Changed,
    Failed(String),
}

fn cname(name: &std::ffi::OsStr) -> Option<CString> {
    CString::new(name.as_bytes()).ok()
}

fn file_name(c: &Checked) -> String {
    c.path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl<P: Panel> Broker<P> {
    pub fn new(cfg: Config, panel: P) -> Self {
        Self {
            env_identity: identity(&cfg.env_dir),
            cfg,
            panel,
            live: Vec::new(),
            limiter: Limiter::default(),
            tainted: false,
            stopping: false,
            waiting: None,
        }
    }

    /// The guest stopped waiting for the request being served: its `clean` removed the ack.
    fn guest_left(&self) -> bool {
        let Some(id) = &self.waiting else {
            return false;
        };
        let mb = self.mailbox();
        guestfs::open_dir(&self.cfg.env_dir, &mb)
            .map_or(true, |d| age(&d, &wire::ack_name(id)).is_none())
    }

    pub fn panel(&mut self) -> &mut P {
        &mut self.panel
    }

    fn log(&self, v: Value) {
        let Some(p) = &self.cfg.log else {
            return;
        };
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            let _ = writeln!(f, "{v}");
        }
    }

    pub fn mailbox(&self) -> PathBuf {
        self.cfg.env_dir.join(wire::MAILBOX_REL)
    }

    /// The mailbox folder exists (made without following a link the guest planted).
    pub fn prepare(&self) -> crate::error::Result<()> {
        guestfs::create_dir_all(&self.cfg.env_dir, &self.mailbox()).map(drop)
    }

    /// The heartbeat the guest checks before it asks (also from another thread: a panel
    /// blocks the broker's own loop for as long as the person takes).
    pub fn beat(env_dir: &Path) -> crate::error::Result<()> {
        let p = env_dir.join(wire::MAILBOX_REL).join(wire::ALIVE_FILE);
        guestfs::write_atomic(env_dir, &p, b"", 0o644)
    }

    /// A broker that starts: an interrupted write-back of an earlier one is told to the
    /// person, and the environment's old records go (their descriptors went with that broker).
    pub fn start(&mut self) {
        clear_stage(&self.cfg.stage);
        let old = match store::forget_env(&self.cfg.store, &self.cfg.env_id) {
            Ok(o) => o,
            Err(e) => {
                self.log(json!({"event": "store", "error": e.to_string()}));
                return;
            }
        };
        for g in old.iter().filter(|g| g.pushing) {
            let text = format!(
                "Writing the changes of a Windows app to \u{201c}{}\u{201d} was interrupted, so that file may be incomplete. The app's version is still in Windows at {}.",
                crate::grants::untrusted_text(&g.path.to_string_lossy(), 300),
                g.windows_path
            );
            self.panel.alert("A save did not finish", &text, &["OK"]);
            self.panel.end();
        }
    }

    /// Serve up to [`REQUESTS_PER_POLL`] requests; returns how many.
    pub fn poll(&mut self, now: Instant) -> usize {
        let mb = self.mailbox();
        let Ok(dir) = guestfs::open_dir(&self.cfg.env_dir, &mb) else {
            let _ = self.prepare();
            return 0;
        };
        let Ok(names) = guestfs::list_at_max(&dir, &mb, MAILBOX_SCAN) else {
            return 0;
        };
        let mut ids: Vec<String> = Vec::new();
        for n in &names {
            let Ok(n) = n.to_str() else {
                continue;
            };
            if let Some(id) = wire::id_of_request(n) {
                ids.push(id.to_string());
            } else if n != wire::ALIVE_FILE && leftover(&dir, n) {
                let _ = guestfs::unlink_in(&dir, n, &mb);
            }
        }
        ids.sort();
        ids.truncate(REQUESTS_PER_POLL);
        let served = ids.len();
        for id in ids {
            self.serve_one(&dir, &id, now);
        }
        served
    }

    fn serve_one(&mut self, dir: &OwnedFd, id: &str, now: Instant) {
        let mb = self.mailbox();
        let req_path = mb.join(wire::request_name(id));
        let stale = age(dir, &wire::request_name(id)).is_none_or(|a| a > STALE_REQUEST);
        let bytes = guestfs::read_capped(&self.cfg.env_dir, &req_path, wire::MAX_RECORD as u64);
        let _ = guestfs::unlink_in(dir, &wire::request_name(id), &mb);
        let env_dir = self.cfg.env_dir.clone();
        let put = |name: String, body: &[u8]| {
            guestfs::write_atomic(&env_dir, &mb.join(name), body, 0o644)
        };
        let Some(req) = bytes.ok().and_then(|b| Request::parse(&b)) else {
            let _ = put(
                wire::response_name(id),
                Response::UseWine.encode().as_bytes(),
            );
            self.log(json!({"event": "request", "id": id, "outcome": "damaged"}));
            return;
        };
        if stale {
            // the guest already went to Wine's dialog: a panel now would show twice
            let _ = put(
                wire::response_name(id),
                Response::UseWine.encode().as_bytes(),
            );
            self.log(json!({"event": "request", "id": id, "outcome": "stale"}));
            return;
        }
        if put(wire::ack_name(id), b"").is_err() {
            return;
        }
        self.waiting = Some(id.to_string());
        let resp = self.serve(&req, now);
        self.waiting = None;
        let outcome = match &resp {
            Response::Picked { names, .. } => format!("picked {}", names.len()),
            Response::Cancel => "cancel".into(),
            Response::UseWine => "wine".into(),
        };
        self.log(json!({"event": "request", "id": id, "kind": format!("{:?}", req.kind), "outcome": outcome}));
        if put(wire::response_name(id), resp.encode().as_bytes()).is_err() {
            self.log(json!({"event": "response", "id": id, "error": "not written"}));
        }
    }

    /// One dialog, start to end.
    pub fn serve(&mut self, req: &Request, now: Instant) -> Response {
        if req.folders {
            return Response::UseWine;
        }
        if self.limiter.refusing(now) {
            return Response::Cancel;
        }
        let spec = rules::panel_spec(req, self.start_dir(&req.initial_dir));
        let resp = self.rounds(req, &spec, now);
        self.panel.end();
        resp
    }

    /// The Mac folder of a copy this broker made, when the guest's initial folder names its
    /// Windows folder (never the guest's own word for a Mac place).
    fn start_dir(&self, initial: &str) -> Option<String> {
        let want = initial.trim_end_matches('\\');
        if want.is_empty() {
            return None;
        }
        self.live.iter().find_map(|l| {
            let (dir, _) = l.windows_path.rsplit_once('\\')?;
            dir.eq_ignore_ascii_case(want)
                .then(|| {
                    l.mac_path
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                })
                .flatten()
        })
    }

    fn rounds(&mut self, req: &Request, spec: &wire::PanelSpec, now: Instant) -> Response {
        for _ in 0..MAX_ROUNDS {
            let homes = &self.cfg.homes;
            let mut pre = |p: &Path| precheck_save(p, homes);
            let why = match self.panel.show(spec, &mut pre) {
                Shown::Cancel => {
                    self.limiter.cancelled(now);
                    return Response::Cancel;
                }
                Shown::Wine => return Response::UseWine,
                Shown::Failed(why) => {
                    self.log(json!({"event": "panel", "error": why}));
                    return Response::UseWine;
                }
                Shown::Refused(why) => why,
                Shown::Picked(picks) if self.guest_left() => {
                    // the app stopped waiting (it quit, or its wait ended): no copy, no grant
                    if picks.iter().any(|p| p.created) {
                        self.panel.remove_created();
                    }
                    self.log(json!({"event": "request", "outcome": "guest left"}));
                    return Response::Cancel;
                }
                Shown::Picked(picks) => match self.accept(req, picks) {
                    Ok(r) => return r,
                    Err(why) => why,
                },
            };
            self.panel.alert("This file cannot be used", &why, &["OK"]);
        }
        // a guest that asks again and again for what is always refused is a dialog in a loop
        self.limiter.cancelled(now);
        Response::Cancel
    }

    /// Check every pick; on success put the copies in place and record the grants.
    fn accept(&mut self, req: &Request, picks: Vec<Pick>) -> Result<Response, String> {
        let save = req.kind == Kind::Save;
        let mut checked = Vec::new();
        let mut refusal = None;
        for p in &picks {
            match self.check_pick(p, save) {
                Ok(c) => checked.push(c),
                Err(why) => {
                    refusal = Some(why);
                    break;
                }
            }
        }
        let created = picks.iter().any(|p| p.created);
        let res = match refusal {
            Some(why) => Err(why),
            None => self.deliver(req, picks, checked),
        };
        if res.is_err() && created {
            // a Save target nobody will write: it goes again, whatever step failed
            self.panel.remove_created();
        }
        res
    }

    fn check_pick(&self, p: &Pick, save: bool) -> Result<Checked, String> {
        let c = describe(&p.fd).map_err(|e| format!("The file cannot be used: {e}."))?;
        if c.is_dir {
            return Err("Choose a file, not a folder.".into());
        }
        check_rules(&c, Asker::Agent, &self.cfg.homes).map_err(|e| rules::rule_text(&e, &c))?;
        if save {
            let st = fstat(p.fd.as_raw_fd()).ok_or("The file cannot be read.")?;
            if let Some(why) = rules::write_refusal(&c.path, u32::from(st.st_mode), c.nlink) {
                return Err(why);
            }
            if !p.writable {
                return Err("This file cannot be written.".into());
            }
        }
        Ok(c)
    }

    fn deliver(
        &mut self,
        req: &Request,
        picks: Vec<Pick>,
        checked: Vec<Checked>,
    ) -> Result<Response, String> {
        let save = req.kind == Kind::Save;
        let user = crate::mapped::profile_user(&self.cfg.env_dir);
        let dir_id = crate::grants::new_id("d")
            .trim_start_matches("d-")
            .to_string();
        let host_dir = self
            .cfg
            .env_dir
            .join(format!("drive_c/users/{user}/Mac Files/{dir_id}"));
        let windows_dir = format!("C:\\users\\{user}\\Mac Files\\{dir_id}");
        let dfd = guestfs::create_dir_all(&self.cfg.env_dir, &host_dir)
            .map_err(|e| format!("The copy could not be made: {e}."))?;
        let mut names: Vec<String> = Vec::new();
        let mut made: Vec<Live> = Vec::new();
        for (p, c) in picks.into_iter().zip(checked) {
            let name = rules::unique_name(
                &rules::windows_name(&file_name(&c), req.ascii_names),
                &names,
            );
            let seen = if save {
                None
            } else {
                match place_copy(&p.fd, &self.cfg.stage, &dfd, &name) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        for l in &made {
                            let _ = remove_copy(&self.cfg.env_dir, &l.copy);
                        }
                        return Err(format!("The copy could not be made: {e}."));
                    }
                }
            };
            let mac_state = fstat(p.fd.as_raw_fd())
                .map(|s| state_of(&s))
                .unwrap_or_default();
            names.push(name.clone());
            made.push(Live {
                id: crate::grants::new_id("fgr"),
                fd: p.fd,
                writable: p.writable,
                save,
                mac_path: c.path,
                mac_state,
                copy: host_dir.join(&name),
                windows_path: format!("{windows_dir}\\{name}"),
                seen,
                pending: None,
                agreed: false,
                stopped: false,
                created: p.created,
            });
        }
        for l in &made {
            let g = FileGrant {
                id: l.id.clone(),
                env: self.cfg.env_id.clone(),
                path: l.mac_path.clone(),
                mode: if save { "save" } else { "open" }.into(),
                windows_path: l.windows_path.clone(),
                added_ms: crate::grants::now_ms(),
                pushing: false,
            };
            if let Err(e) = store::add(&self.cfg.store, g) {
                // a grant that cannot be listed cannot be revoked: none at all
                for l in &made {
                    let _ = store::revoke(&self.cfg.store, &l.id);
                    let _ = remove_copy(&self.cfg.env_dir, &l.copy);
                }
                return Err(format!("The file could not be recorded: {e}."));
            }
        }
        if !self.tainted {
            match crate::mapped::taint(&self.cfg.store, &self.cfg.env_id) {
                Ok(()) => self.tainted = true,
                Err(e) => self.log(json!({"event": "taint", "error": e.to_string()})),
            }
        }
        self.live.extend(made);
        let filter = rules::filter_index(req, names.first().map_or("", String::as_str));
        Ok(Response::Picked {
            dir: windows_dir,
            names,
            filter,
        })
    }

    /// Drop the grants whose records are gone (revoked); their copies go too.
    pub fn revocations(&mut self) {
        let ids = match store::ids_of(&self.cfg.store, &self.cfg.env_id) {
            Ok(ids) => ids,
            Err(e) => {
                // fail closed: no write-back without a readable record; copies stay
                self.log(json!({"event": "store", "error": e.to_string()}));
                self.live.clear();
                return;
            }
        };
        let env_dir = self.cfg.env_dir.clone();
        self.live.retain(|l| {
            let keep = ids.contains(&l.id);
            if !keep {
                let _ = remove_copy(&env_dir, &l.copy);
            }
            keep
        });
    }

    /// Write back copies that changed and then stayed unchanged for [`DEBOUNCE`] (all changes
    /// at once when `last`: the broker is stopping).
    pub fn sync(&mut self, now: Instant, last: bool) {
        // a revoke made while a panel or an alert was up counts before any write
        self.revocations();
        if self.env_replaced() {
            return;
        }
        for i in 0..self.live.len() {
            if self.live[i].stopped {
                continue;
            }
            let Some(st) = copy_state(&self.cfg.env_dir, &self.live[i].copy) else {
                continue;
            };
            let l = &mut self.live[i];
            if Some(st) == l.seen {
                l.pending = None;
                continue;
            }
            let due = match l.pending {
                Some((p, t)) if p == st => last || now.duration_since(t) >= DEBOUNCE,
                _ => {
                    l.pending = Some((st, now));
                    last
                }
            };
            if due {
                self.push(i, st);
            }
        }
        // a grant revoked during this pass (its record went while an alert was up)
        self.revocations();
    }

    /// The prefix at \`env_dir\` is no longer the one this broker started on (a reset, destroy or
    /// snapshot restore swapped it): every grant stops, nothing more is written back.
    fn env_replaced(&mut self) -> bool {
        if identity(&self.cfg.env_dir) == self.env_identity {
            return false;
        }
        if self.live.iter().any(|l| !l.stopped) {
            self.log(json!({"event": "push", "error": "the environment was replaced"}));
        }
        for l in &mut self.live {
            l.stopped = true;
        }
        true
    }

    fn stop_with(&mut self, i: usize, title: &str, text: String) {
        self.live[i].stopped = true;
        if self.stopping {
            let id = self.live[i].id.clone();
            self.log(json!({"event": "push", "id": id, "stopping": true, "error": format!("{title}: {text}")}));
            return;
        }
        self.panel.alert(title, &text, &["OK"]);
        self.panel.end();
    }

    fn push(&mut self, i: usize, st: FileState) {
        let name = self.live[i]
            .mac_path
            .file_name()
            .map(|n| crate::grants::untrusted_text(&n.to_string_lossy(), 80))
            .unwrap_or_default();
        let stays = format!(
            "The changes stay in Windows at {}.",
            self.live[i].windows_path
        );
        if st.0 > MAX_WRITE_BACK {
            return self.stop_with(
                i,
                "The file is too large",
                format!("\u{201c}{name}\u{201d} is over 8 GB, so it was not written back. {stays}"),
            );
        }
        if !self.live[i].save && !self.live[i].agreed && self.stopping {
            // no one can be asked now: as "Keep Only in Windows"
            self.live[i].stopped = true;
            let id = self.live[i].id.clone();
            self.log(json!({"event": "push", "id": id, "stopping": true, "kept": "not agreed"}));
            return;
        }
        if !self.live[i].save && !self.live[i].agreed {
            let a = self.panel.alert(
                "Replace the Mac file?",
                &format!("A Windows app changed its copy of \u{201c}{name}\u{201d}. Replace the file on your Mac with it?"),
                &["Replace", "Keep Only in Windows"],
            );
            self.panel.end();
            if a != Some(0) {
                self.live[i].stopped = true;
                return;
            }
            self.live[i].agreed = true;
        }
        if !self.live[i].writable {
            return self.stop_with(
                i,
                "The Mac file is read-only",
                format!("\u{201c}{name}\u{201d} cannot be written. {stays}"),
            );
        }
        let Some(mac) = fstat(self.live[i].fd.as_raw_fd()) else {
            return self.stop_with(i, "The Mac file is gone", stays);
        };
        if mac.st_nlink == 0 {
            return self.stop_with(
                i,
                "The Mac file was moved or deleted",
                format!("\u{201c}{name}\u{201d} is no longer there. {stays}"),
            );
        }
        // where the file is now (it may have been moved since the pick): the rules again
        let c = match describe(&self.live[i].fd) {
            Ok(c) => c,
            Err(_) => return self.stop_with(i, "The Mac file is gone", stays),
        };
        if let Err(e) = check_rules(&c, Asker::Agent, &self.cfg.homes) {
            let why = rules::rule_text(&e, &c);
            return self.stop_with(
                i,
                "The Mac file cannot be written",
                format!("{why} {stays}"),
            );
        }
        if let Some(why) =
            rules::write_refusal(&c.path, u32::from(mac.st_mode), u64::from(mac.st_nlink))
        {
            return self.stop_with(
                i,
                "The Mac file cannot be written",
                format!("{why} {stays}"),
            );
        }
        if state_of(&mac) != self.live[i].mac_state {
            return self.stop_with(i, "The Mac file changed", format!("\u{201c}{name}\u{201d} was changed on your Mac since the Windows app got it, so it was not replaced. {stays}"));
        }
        let free = free_bytes(&self.live[i].fd);
        if !enough_space(free, st.0) {
            // try again at the next change
            self.live[i].seen = Some(st);
            self.live[i].pending = None;
            if self.stopping {
                let id = self.live[i].id.clone();
                self.log(json!({"event": "push", "id": id, "stopping": true, "error": "not enough space"}));
                return;
            }
            self.panel.alert(
                "Not enough space on the Mac",
                &format!("\u{201c}{name}\u{201d} was not replaced. {stays}"),
                &["OK"],
            );
            self.panel.end();
            return;
        }
        // the alert or a long write-back before this one may have outlasted stop's wait, so the
        // prefix can have been swapped since the pass began: checked right before the write
        if self.env_replaced() {
            return;
        }
        let id = self.live[i].id.clone();
        if let Err(e) = store::set_pushing(&self.cfg.store, &id, true) {
            // revoked meanwhile (or the store is unreadable): never written; the pass's
            // revocations drop it
            self.live[i].stopped = true;
            self.log(json!({"event": "push", "id": id, "error": e.to_string()}));
            return;
        }
        let res = write_back(&self.cfg.env_dir, &self.live[i].copy, &self.live[i].fd, st);
        let _ = store::set_pushing(&self.cfg.store, &id, false);
        // what the Mac file is now, whatever was written: ours, not a Mac-side change
        let l = &mut self.live[i];
        if let Some(m) = fstat(l.fd.as_raw_fd()) {
            l.mac_state = state_of(&m);
        }
        match res {
            Ok(()) => {
                l.seen = Some(st);
                l.pending = None;
                self.log(json!({"event": "push", "id": id, "bytes": st.0}));
            }
            Err(WriteBack::Changed) => {
                // the debounce starts again from the copy's new state
                l.pending = None;
                self.log(json!({"event": "push", "id": id, "error": "the copy changed"}));
            }
            Err(WriteBack::Failed(e)) => {
                self.log(json!({"event": "push", "id": id, "error": e.clone()}));
                self.stop_with(i, "The Mac file was not replaced", format!("{e} {stays}"));
            }
        }
    }

    /// The broker stops: a last write-back, then the session's grants end (the copies stay).
    pub fn shutdown(&mut self, now: Instant) {
        self.stopping = true;
        self.sync(now, true);
        // a Save target the app never wrote (no copy ever appeared): empty, still that file (the
        // panel helper is gone, so the broker removes it through the descriptor it holds)
        for l in self
            .live
            .iter()
            .filter(|l| l.save && l.created && l.seen.is_none())
        {
            match vmmate_filewire::unix::remove_created(&l.mac_path, &l.fd) {
                Ok(true) => {
                    self.log(json!({"event": "stop", "id": l.id, "removed": "empty save target"}))
                }
                Ok(false) => {}
                Err(e) => self.log(json!({"event": "stop", "id": l.id, "error": e.to_string()})),
            }
        }
        let _ = store::forget_env(&self.cfg.store, &self.cfg.env_id);
        self.live.clear();
    }

    #[cfg(test)]
    fn live_ids(&self) -> Vec<String> {
        self.live.iter().map(|l| l.id.clone()).collect()
    }
}

/// The rules a Save target must meet by its path alone, before the panel's process makes it.
fn precheck_save(p: &Path, homes: &Homes) -> Option<String> {
    if !p.is_absolute() || p.components().any(|c| c == Component::ParentDir) {
        return Some("The file cannot be used here.".into());
    }
    let c = Checked {
        path: p.to_path_buf(),
        volume: String::new(),
        file_id: 0,
        is_dir: false,
        network: false,
        case_sensitive: false,
        size: 0,
        nlink: 1,
    };
    if let Err(e) = check_rules(&c, Asker::Agent, homes) {
        return Some(rules::rule_text(&e, &c));
    }
    rules::write_refusal(p, 0, 0)
}

fn leftover(dir: &OwnedFd, name: &str) -> bool {
    let Some(c) = cname(std::ffi::OsStr::new(name)) else {
        return false;
    };
    // SAFETY: a zeroed stat is a valid out buffer; dir is open, c a valid name.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            c.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return false;
    }
    let age = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
        - st.st_mtime;
    age > LEFTOVER_AGE.as_secs() as i64
}

/// A copy of the open file `src` as `name` in `dir`: an APFS clone when it can be (constant
/// time), else the bytes. The clone is made and settled in the broker's own `stage` folder, which
/// the guest cannot reach, and only then renamed into `dir` (never over an entry there): so no
/// guest process can swap another file in while its mode and flags are set. A clone keeps the Mac
/// file's BSD flags; `uchg` and `uappnd` are cleared (the copy must stay changeable and removable),
/// the others (`UF_COMPRESSED` above all) stay. Mode 0644 either way. Returns the copy's state.
fn place_copy(src: &OwnedFd, stage: &Path, dir: &OwnedFd, name: &str) -> Result<FileState, String> {
    let c = cname(std::ffi::OsStr::new(name)).ok_or("bad name")?;
    let Ok((sfd, tmp, f)) = clone_settled(src, stage) else {
        return copy_bytes(src, dir, &c).map_err(|e| e.to_string());
    };
    #[cfg(test)]
    let forced = FORCE_EXDEV.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let forced = false;
    // SAFETY: sfd and dir open, tmp and c valid names; never over an existing entry.
    let moved = !forced
        && unsafe {
            libc::renameatx_np(
                sfd.as_raw_fd(),
                tmp.as_ptr(),
                dir.as_raw_fd(),
                c.as_ptr(),
                libc::RENAME_EXCL,
            )
        } == 0;
    if !moved {
        let e = if forced {
            std::io::Error::from_raw_os_error(libc::EXDEV)
        } else {
            std::io::Error::last_os_error()
        };
        // SAFETY: sfd open, tmp valid (the clone in the broker's own folder).
        unsafe { libc::unlinkat(sfd.as_raw_fd(), tmp.as_ptr(), 0) };
        if e.raw_os_error() == Some(libc::EXDEV) {
            // the environment is on another volume than the stage
            return copy_bytes(src, dir, &c).map_err(|e| e.to_string());
        }
        return Err(e.to_string());
    }
    // the inode as it landed (a rename may change its ctime), through the descriptor
    fstat(f.as_raw_fd())
        .map(|s| state_of(&s))
        .ok_or_else(|| std::io::Error::last_os_error().to_string())
}

#[cfg(test)]
thread_local! {
    /// Tests: the rename into the environment fails as across volumes.
    static FORCE_EXDEV: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The stage, opened: a real folder (no link), this user's, private (no group or other access).
fn open_stage(stage: &Path) -> std::io::Result<OwnedFd> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(stage) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let p = cname(stage.as_os_str()).ok_or_else(|| std::io::Error::other("NUL"))?;
    // SAFETY: p valid; O_NOFOLLOW refuses a link at the last component.
    let d = unsafe {
        libc::open(
            p.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if d < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: just opened, owned here.
    let d = unsafe { OwnedFd::from_raw_fd(d) };
    let st = fstat(d.as_raw_fd()).ok_or_else(std::io::Error::last_os_error)?;
    // SAFETY: no arguments.
    let me = unsafe { libc::geteuid() };
    if st.st_uid != me || st.st_mode & 0o077 != 0 {
        return Err(std::io::Error::other("the stage is not the broker's own"));
    }
    Ok(d)
}

/// A settled clone, judged on its own descriptor: a lone regular file of this user, without
/// `uchg`/`uappnd` or any system flag.
fn settled_ok(st: &libc::stat) -> std::io::Result<()> {
    // SAFETY: no arguments.
    let me = unsafe { libc::geteuid() };
    if st.st_mode & libc::S_IFMT != libc::S_IFREG || st.st_nlink != 1 || st.st_uid != me {
        return Err(std::io::Error::other(
            "the clone is not a lone file of ours",
        ));
    }
    let bad = libc::SF_IMMUTABLE | libc::SF_APPEND | libc::UF_IMMUTABLE | libc::UF_APPEND;
    if st.st_flags & bad != 0 {
        return Err(std::io::Error::other("the clone keeps flags that block it"));
    }
    Ok(())
}

/// Clone `src` into `stage` and settle it there: `uchg`/`uappnd` cleared, mode 0644, opened, and
/// judged on that descriptor ([`settled_ok`]). Anything that fails leaves no clone behind.
/// Returns the stage, the clone's name in it and the clone.
fn clone_settled(src: &OwnedFd, stage: &Path) -> std::io::Result<(OwnedFd, CString, OwnedFd)> {
    let sfd = open_stage(stage)?;
    let id = crate::grants::new_id("c");
    let tmp = cname(std::ffi::OsStr::new(&id)).ok_or_else(|| std::io::Error::other("NUL"))?;
    let path = cname(stage.join(&id).as_os_str()).ok_or_else(|| std::io::Error::other("NUL"))?;
    // SAFETY: both descriptors open, tmp a valid name. CLONE_NOOWNERCOPY: ours, not theirs.
    if unsafe { libc::fclonefileat(src.as_raw_fd(), sfd.as_raw_fd(), tmp.as_ptr(), 0x0002) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let settled = (|| {
        // SAFETY: a zeroed stat is a valid out buffer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: sfd open, tmp valid, st a valid out pointer; the name is not followed.
        if unsafe {
            libc::fstatat(
                sfd.as_raw_fd(),
                tmp.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(std::io::Error::other("the clone is not a file"));
        }
        let keep = st.st_flags & !(libc::UF_IMMUTABLE | libc::UF_APPEND);
        // uchg blocks the chmod, and there is no chflagsat: by path, in the broker's own folder
        // SAFETY: path valid (a regular file in the stage, just checked).
        if keep != st.st_flags && unsafe { lchflags(path.as_ptr(), keep) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // before the open: a clone whose mode the owner cannot read must still open
        // SAFETY: sfd open, tmp valid; never through a link.
        if unsafe {
            libc::fchmodat(
                sfd.as_raw_fd(),
                tmp.as_ptr(),
                0o644,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: sfd open, tmp valid; O_NOFOLLOW|O_NONBLOCK never opens a link or waits on a FIFO.
        let f = unsafe {
            libc::openat(
                sfd.as_raw_fd(),
                tmp.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if f < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: just opened, owned here.
        let f = unsafe { OwnedFd::from_raw_fd(f) };
        settled_ok(&fstat(f.as_raw_fd()).ok_or_else(std::io::Error::last_os_error)?)?;
        Ok(f)
    })();
    match settled {
        Ok(f) => Ok((sfd, tmp, f)),
        Err(e) => {
            // SAFETY: path and tmp valid; clears what blocks the unlink, then removes it.
            unsafe {
                lchflags(path.as_ptr(), 0);
                libc::unlinkat(sfd.as_raw_fd(), tmp.as_ptr(), 0);
            }
            Err(e)
        }
    }
}

unsafe extern "C" {
    /// macOS libSystem: chflags(2) on a link itself.
    fn lchflags(path: *const libc::c_char, flags: libc::c_uint) -> libc::c_int;
}

/// Remove what a crash left in the stage (clones between their making and their rename): flags
/// cleared first, as `uchg` blocks the unlink. A stage that is not the broker's own is left alone.
fn clear_stage(stage: &Path) {
    let Ok(sfd) = open_stage(stage) else {
        return;
    };
    let Ok(names) = std::fs::read_dir(stage) else {
        return;
    };
    for n in names.flatten().map(|e| e.file_name()) {
        let (Some(c), Some(p)) = (cname(&n), cname(stage.join(&n).as_os_str())) else {
            continue;
        };
        // SAFETY: valid names in the broker's own folder; lchflags never follows a link.
        unsafe {
            lchflags(p.as_ptr(), 0);
            libc::unlinkat(sfd.as_raw_fd(), c.as_ptr(), 0);
        }
    }
}

/// The bytes of `src` as `name` in `dir`, made by the broker (mode 0644, no flags); its state,
/// through the descriptor that wrote it.
fn copy_bytes(src: &OwnedFd, dir: &OwnedFd, name: &CString) -> std::io::Result<FileState> {
    use std::io::Write;
    let mut tmp = name.as_bytes().to_vec();
    tmp.extend_from_slice(b".vmmate-tmp");
    let tmp = CString::new(tmp).map_err(|_| std::io::Error::other("NUL"))?;
    // SAFETY: dir open, tmp valid (a leftover temporary is ours to remove).
    unsafe { libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0) };
    // SAFETY: dir open, tmp valid; O_EXCL|O_NOFOLLOW never opens an existing entry or a link.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd was just opened and is owned here.
    let mut out = unsafe { std::fs::File::from_raw_fd(fd) };
    // 0644 whatever the umask
    out.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    let input = std::fs::File::from(src.try_clone()?);
    let res = (|| {
        let mut buf = vec![0u8; CHUNK];
        let mut off = 0u64;
        loop {
            let n = std::os::unix::fs::FileExt::read_at(&input, &mut buf, off)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            off += n as u64;
        }
        out.sync_all()
    })();
    let done = res.and_then(|()| {
        // SAFETY: dir open; both names valid; never over an entry the guest put at the name.
        if unsafe {
            libc::renameatx_np(
                dir.as_raw_fd(),
                tmp.as_ptr(),
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::RENAME_EXCL,
            )
        } == 0
        {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    });
    if let Err(e) = done {
        // SAFETY: dir open, tmp valid.
        unsafe { libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0) };
        return Err(e);
    }
    fstat(out.as_raw_fd())
        .map(|s| state_of(&s))
        .ok_or_else(std::io::Error::last_os_error)
}

/// The copy's state: None when it is not there, nor a lone regular file (a link, a FIFO, a
/// hard link the guest made: never read).
/// Room for a write-back of \`len\` bytes. The whole length counts, not the growth over the Mac
/// file: the guest copy is an APFS clone of it, so every byte written into the Mac file takes a
/// new block, and running out midway would leave it torn.
fn enough_space(free: u64, len: u64) -> bool {
    free >= len.saturating_add(SPACE_MARGIN)
}

fn copy_state(env_dir: &Path, copy: &Path) -> Option<FileState> {
    let dir = guestfs::open_dir(env_dir, copy.parent()?).ok()?;
    let c = cname(copy.file_name()?)?;
    // SAFETY: a zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dir open, c valid, st a valid out pointer.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            c.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return None;
    }
    (st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_nlink == 1).then(|| state_of(&st))
}

fn remove_copy(env_dir: &Path, copy: &Path) -> crate::error::Result<()> {
    let parent = copy.parent().unwrap_or(env_dir);
    let dir = guestfs::open_dir(env_dir, parent)?;
    if let Some(n) = copy.file_name().and_then(|n| n.to_str()) {
        guestfs::unlink_in(&dir, n, parent)?;
    }
    // the dialog's folder goes with its last copy
    if let (Some(gp), Some(dn)) = (parent.parent(), parent.file_name().and_then(cname))
        && let Ok(g) = guestfs::open_dir(env_dir, gp)
    {
        // SAFETY: g open, dn valid; fails (kept) while the folder holds anything.
        unsafe { libc::unlinkat(g.as_raw_fd(), dn.as_ptr(), libc::AT_REMOVEDIR) };
    }
    Ok(())
}

fn free_bytes(fd: &OwnedFd) -> u64 {
    // SAFETY: a zeroed statfs is a valid out buffer; fd is open.
    let mut sf: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::fstatfs(fd.as_raw_fd(), &mut sf) } != 0 {
        return 0;
    }
    sf.f_bavail.saturating_mul(u64::from(sf.f_bsize))
}

/// The copy's bytes into the Mac file, in place through its descriptor (never by path: a
/// by-path write may raise a privacy prompt), then truncated and synced. Exactly `want.0` bytes,
/// and only from the copy the debounce saw: a copy that is not in state `want` before or after
/// (grown sparse, appended to, replaced) is `Changed`, so the length the space check judged
/// bounds the write.
fn write_back(
    env_dir: &Path,
    copy: &Path,
    mac: &OwnedFd,
    want: FileState,
) -> Result<(), WriteBack> {
    let f = guestfs::open_file(env_dir, copy).map_err(|_| WriteBack::Changed)?;
    let st = fstat(f.as_raw_fd()).ok_or(WriteBack::Changed)?;
    if st.st_nlink != 1 || state_of(&st) != want {
        return Err(WriteBack::Changed);
    }
    let failed = |e: std::io::Error| WriteBack::Failed(format!("Writing failed ({e})."));
    let len = want.0;
    let mut buf = vec![0u8; CHUNK];
    let mut off = 0u64;
    while off < len {
        let take = usize::try_from(len - off).map_or(CHUNK, |r| r.min(CHUNK));
        let n = match std::os::unix::fs::FileExt::read_at(&f, &mut buf[..take], off) {
            Ok(0) => return Err(WriteBack::Changed),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(WriteBack::Changed),
        };
        let mut w = 0;
        while w < n {
            // SAFETY: buf[w..n] is valid; mac is open for writing.
            let k = unsafe {
                libc::pwrite(
                    mac.as_raw_fd(),
                    buf[w..n].as_ptr().cast(),
                    n - w,
                    (off + w as u64) as libc::off_t,
                )
            };
            if k < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(failed(e));
            }
            w += k as usize;
        }
        off += n as u64;
    }
    // SAFETY: mac is open.
    if unsafe { libc::ftruncate(mac.as_raw_fd(), len as libc::off_t) } != 0 {
        return Err(failed(std::io::Error::last_os_error()));
    }
    // SAFETY: mac is open.
    unsafe { libc::fsync(mac.as_raw_fd()) };
    match fstat(f.as_raw_fd()) {
        Some(after) if state_of(&after) == want => Ok(()),
        _ => Err(WriteBack::Changed),
    }
}

/// How long ago the entry `name` of `dir` was last modified (None: not there).
fn age(dir: &OwnedFd, name: &str) -> Option<Duration> {
    let c = cname(std::ffi::OsStr::new(name))?;
    // SAFETY: a zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dir open, c valid, st a valid out pointer.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            c.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return None;
    }
    let t = std::time::UNIX_EPOCH
        + Duration::new(
            u64::try_from(st.st_mtime).ok()?,
            u32::try_from(st.st_mtime_nsec).ok()?,
        );
    Some(
        std::time::SystemTime::now()
            .duration_since(t)
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::super::panel::Scripted;
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct T {
        root: PathBuf,
        home: PathBuf,
        env: PathBuf,
        data: PathBuf,
    }

    impl T {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("fdb-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let root = std::fs::canonicalize(&root).unwrap();
            let home = root.join("home");
            let data = home.join(".vmmate");
            let env = data.join("envs/e1");
            for d in [
                &home.join("Documents"),
                &data,
                &env.join("drive_c/users/vmmate"),
            ] {
                std::fs::create_dir_all(d).unwrap();
            }
            Self {
                root,
                home,
                env,
                data,
            }
        }

        fn broker(&self, lines: &[&str]) -> Broker<Scripted> {
            let cfg = Config {
                env_id: "e1".into(),
                env_dir: self.env.clone(),
                homes: Homes {
                    user: self.home.clone(),
                    vmmate: vec![self.data.clone()],
                    known: true,
                },
                store: Store::new(&self.data),
                log: None,
                stage: self.root.join("stage"),
            };
            Broker::new(cfg, Scripted::new(lines.iter().copied()))
        }

        fn doc(&self, name: &str, body: &[u8]) -> PathBuf {
            let p = self.home.join("Documents").join(name);
            std::fs::write(&p, body).unwrap();
            p
        }

        fn host_of(&self, dir: &str, name: &str) -> PathBuf {
            let rel = dir.strip_prefix("C:\\").unwrap().replace('\\', "/");
            self.env.join("drive_c").join(rel).join(name)
        }
    }

    impl Drop for T {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn open_req() -> Request {
        Request {
            kind: Kind::Open,
            app: "Notepad".into(),
            ..Default::default()
        }
    }

    fn picked(r: Response) -> (String, Vec<String>) {
        match r {
            Response::Picked { dir, names, .. } => (dir, names),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_open_pick_becomes_a_copy_and_a_grant() {
        let t = T::new("open");
        let a = t.doc("a:b.txt", b"hello");
        let mut b = t.broker(&[&format!("open {}", a.display())]);
        let now = Instant::now();
        let (dir, names) = picked(b.serve(&open_req(), now));
        assert!(dir.starts_with("C:\\users\\vmmate\\Mac Files\\"), "{dir}");
        assert_eq!(names, ["a_b.txt"]);
        let copy = t.host_of(&dir, &names[0]);
        assert_eq!(std::fs::read(&copy).unwrap(), b"hello");
        assert_eq!(
            std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let g = store::all(&b.cfg.store).unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].mode, "open");
        assert_eq!(g[0].path, a);
        assert!(crate::mapped::tainted(&b.cfg.store, "e1"));
        assert_eq!(b.panel().ended, 1);
        assert!(b.panel().shown[0].message.contains("Notepad"));
        // the next dialog may start in the pick's Mac folder, named by its Windows folder
        assert_eq!(
            b.start_dir(&format!("{dir}\\")),
            Some(t.home.join("Documents").to_string_lossy().into_owned())
        );
        assert_eq!(b.start_dir("C:\\users\\vmmate\\Documents"), None);
        assert_eq!(b.start_dir(&t.home.to_string_lossy()), None);
    }

    #[test]
    fn refused_picks_alert_and_ask_again() {
        let t = T::new("refuse");
        std::fs::create_dir_all(t.home.join(".ssh")).unwrap();
        std::fs::write(t.home.join(".ssh/id"), b"k").unwrap();
        std::fs::create_dir_all(t.home.join("Library")).unwrap();
        std::fs::write(t.home.join("Library/x"), b"k").unwrap();
        std::fs::write(t.data.join("secret"), b"k").unwrap();
        let ok = t.doc("ok.txt", b"1");
        let lines = [
            format!("open {}", t.home.join(".ssh/id").display()),
            format!("open {}", t.home.join("Library/x").display()),
            format!("open {}", ok.display()),
        ];
        let mut b = t.broker(&lines.iter().map(String::as_str).collect::<Vec<_>>());
        let (_, names) = picked(b.serve(&open_req(), Instant::now()));
        assert_eq!(names, ["ok.txt"]);
        assert_eq!(b.panel().alerts.len(), 2, "{:?}", b.panel().alerts);
        assert!(
            b.panel().alerts[0].contains("keys"),
            "{:?}",
            b.panel().alerts
        );
        assert!(
            b.panel().alerts[1].contains("Library"),
            "{:?}",
            b.panel().alerts
        );
        assert!(
            !b.panel().alerts[0].contains(&*t.home.to_string_lossy()),
            "no full path in the text"
        );

        // three refusals end as a cancel; the vmmate data folder and a folder are refused
        let lines = [
            format!("open {}", t.data.join("secret").display()),
            format!("open {}", t.home.join("Documents").display()),
            "open /nonexistent/file".to_string(),
        ];
        let mut b = t.broker(&lines.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(b.serve(&open_req(), Instant::now()), Response::Cancel);
        assert_eq!(b.panel().alerts.len(), 3, "{:?}", b.panel().alerts);
        assert_eq!(
            store::all(&b.cfg.store).unwrap().len(),
            1,
            "only the first dialog's pick"
        );
    }

    #[test]
    fn links_in_the_pick_path_are_refused() {
        let t = T::new("links");
        let a = t.doc("a.txt", b"x");
        std::os::unix::fs::symlink(&a, t.home.join("Documents/l.txt")).unwrap();
        let mut b = t.broker(&[
            &format!("open {}", t.home.join("Documents/l.txt").display()),
            "cancel",
        ]);
        assert_eq!(b.serve(&open_req(), Instant::now()), Response::Cancel);
        assert_eq!(b.panel().alerts.len(), 1);
    }

    #[test]
    fn cancels_wine_folders_and_the_limiter() {
        let t = T::new("cancel");
        let mut b = t.broker(&["wine", "cancel", "cancel", "cancel"]);
        let now = Instant::now();
        assert_eq!(b.serve(&open_req(), now), Response::UseWine);
        let mut f = open_req();
        f.folders = true;
        assert_eq!(b.serve(&f, now), Response::UseWine);
        for _ in 0..3 {
            assert_eq!(b.serve(&open_req(), now), Response::Cancel);
        }
        let shown = b.panel().shown.len();
        assert_eq!(
            b.serve(&open_req(), now + Duration::from_secs(5)),
            Response::Cancel
        );
        assert_eq!(b.panel().shown.len(), shown, "refused without a panel");
        b.panel = Scripted::new(["bad line"]);
        assert_eq!(
            b.serve(&open_req(), now + Duration::from_secs(70)),
            Response::UseWine,
            "a failed panel is Wine's dialog"
        );
    }

    #[test]
    fn save_creates_checks_and_writes_back() {
        let t = T::new("save");
        let target = t.home.join("Documents/out.txt");
        let mut b = t.broker(&[&format!("save {}", target.display())]);
        let now = Instant::now();
        let mut r = open_req();
        r.kind = Kind::Save;
        r.default_name = "out".into();
        r.def_ext = "txt".into();
        let (dir, names) = picked(b.serve(&r, now));
        assert_eq!(b.panel().shown[0].default_name, "out.txt");
        assert!(target.exists(), "the panel's process made it");
        let copy = t.host_of(&dir, &names[0]);
        assert!(
            !copy.exists(),
            "a Save gets a folder, the app writes the file"
        );
        std::fs::write(&copy, b"saved by the app").unwrap();
        b.sync(now, false);
        assert_eq!(std::fs::read(&target).unwrap(), b"", "debounced");
        b.sync(now + Duration::from_secs(1), false);
        assert_eq!(std::fs::read(&target).unwrap(), b"");
        b.sync(now + Duration::from_secs(3), false);
        assert_eq!(std::fs::read(&target).unwrap(), b"saved by the app");
        assert!(b.panel().alerts.is_empty(), "a Save never asks");
        // shorter content truncates
        std::fs::write(&copy, b"short").unwrap();
        b.sync(now + Duration::from_secs(4), false);
        b.sync(now + Duration::from_secs(7), false);
        assert_eq!(std::fs::read(&target).unwrap(), b"short");
        assert!(!store::all(&b.cfg.store).unwrap()[0].pushing);
    }

    #[test]
    fn save_targets_that_break_write_rules_are_refused_or_removed() {
        let t = T::new("saverules");
        std::fs::create_dir_all(t.home.join("proj/.git")).unwrap();
        let exe = t.doc("tool.sh", b"#!/bin/sh");
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let lines = [
            format!("save {}", t.home.join("proj/.git/config").display()),
            format!("save {}", t.home.join("Documents/x.command").display()),
            format!("save {}", exe.display()),
        ];
        let mut b = t.broker(&lines.iter().map(String::as_str).collect::<Vec<_>>());
        let mut r = open_req();
        r.kind = Kind::Save;
        assert_eq!(b.serve(&r, Instant::now()), Response::Cancel);
        assert_eq!(b.panel().alerts.len(), 3, "{:?}", b.panel().alerts);
        assert!(!t.home.join("proj/.git/config").exists(), "never made");
        assert!(!t.home.join("Documents/x.command").exists(), "never made");

        // a target that passes by path but not on its descriptor is removed again
        let other = t.doc("orig.txt", b"");
        let link = t.home.join("Documents/hard.txt");
        std::fs::hard_link(&other, &link).unwrap();
        let mut b = t.broker(&[&format!("save {}", link.display())]);
        assert_eq!(b.serve(&r, Instant::now()), Response::Cancel);
        assert!(
            b.panel().alerts[0].contains("hard links"),
            "{:?}",
            b.panel().alerts
        );
        assert!(link.exists(), "not made by the panel: kept");

        let target = t.home.join("Documents/new.txt");
        let mut b = t.broker(&[&format!("save {}", target.display())]);
        b.cfg.homes.known = false;
        assert_eq!(b.serve(&r, Instant::now()), Response::Cancel);
        assert!(!target.exists());
    }

    #[test]
    fn open_write_back_asks_once_and_respects_mac_changes() {
        let t = T::new("openback");
        let a = t.doc("a.txt", b"one");
        let mut b = t.broker(&[&format!("open {}", a.display()), "button 0"]);
        let now = Instant::now();
        let (dir, names) = picked(b.serve(&open_req(), now));
        let copy = t.host_of(&dir, &names[0]);
        std::fs::write(&copy, b"two").unwrap();
        b.sync(now, false);
        b.sync(now + Duration::from_secs(3), false);
        assert_eq!(std::fs::read(&a).unwrap(), b"two");
        assert_eq!(b.panel().alerts.len(), 1);
        std::fs::write(&copy, b"three").unwrap();
        b.sync(now + Duration::from_secs(4), false);
        b.sync(now + Duration::from_secs(7), false);
        assert_eq!(std::fs::read(&a).unwrap(), b"three");
        assert_eq!(b.panel().alerts.len(), 1, "asked once");
        // a change on the Mac side wins: no overwrite, an alert
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&a, b"mac edit").unwrap();
        std::fs::write(&copy, b"four").unwrap();
        b.sync(now + Duration::from_secs(8), false);
        b.sync(now + Duration::from_secs(11), false);
        assert_eq!(std::fs::read(&a).unwrap(), b"mac edit");
        assert_eq!(b.panel().alerts.len(), 2, "{:?}", b.panel().alerts);
        assert!(b.panel().alerts[1].contains("changed on your Mac"));
    }

    #[test]
    fn open_write_back_declined_or_deleted() {
        let t = T::new("decline");
        let a = t.doc("a.txt", b"one");
        let c = t.doc("c.txt", b"one");
        let mut b = t.broker(&[
            &format!("open {}", a.display()),
            &format!("open {}", c.display()),
            "button 0",
            "button 0",
            "button 1",
        ]);
        let now = Instant::now();
        let (d1, n1) = picked(b.serve(&open_req(), now));
        let (d2, n2) = picked(b.serve(&open_req(), now));
        let c1 = t.host_of(&d1, &n1[0]);
        let c2 = t.host_of(&d2, &n2[0]);
        std::fs::remove_file(&a).unwrap();
        std::fs::write(&c1, b"x").unwrap();
        std::fs::write(&c2, b"y").unwrap();
        b.sync(now, false);
        b.sync(now + Duration::from_secs(3), true);
        // a: the person agreed (default answer 0), but the file is gone; c: "Keep Only in Windows"
        assert_eq!(std::fs::read(&c).unwrap(), b"one");
        let alerts = &b.panel().alerts;
        assert!(
            alerts.iter().any(|x| x.contains("moved or deleted")),
            "{alerts:?}"
        );
        assert_eq!(std::fs::read(&c1).unwrap(), b"x", "copies stay");
        let n = b.panel().alerts.len();
        std::fs::write(&c2, b"z").unwrap();
        b.sync(now + Duration::from_secs(10), true);
        assert_eq!(b.panel().alerts.len(), n, "not asked again");
    }

    #[test]
    fn copies_must_stay_lone_regular_files() {
        let t = T::new("copyswap");
        let a = t.doc("a.txt", b"one");
        let secret = t.root.join("outside");
        std::fs::write(&secret, b"host secret").unwrap();
        let mut b = t.broker(&[&format!("open {}", a.display()), "button 0"]);
        let now = Instant::now();
        let (dir, names) = picked(b.serve(&open_req(), now));
        let copy = t.host_of(&dir, &names[0]);
        std::fs::remove_file(&copy).unwrap();
        std::os::unix::fs::symlink(&secret, &copy).unwrap();
        b.sync(now, true);
        assert_eq!(
            std::fs::read(&a).unwrap(),
            b"one",
            "a link is never followed"
        );
        std::fs::remove_file(&copy).unwrap();
        std::fs::hard_link(&secret, &copy).unwrap();
        b.sync(now, true);
        assert_eq!(
            std::fs::read(&a).unwrap(),
            b"one",
            "a hard link is never read"
        );
        // the folder swapped for a link
        std::fs::remove_file(&copy).unwrap();
        let host_dir = copy.parent().unwrap().to_path_buf();
        std::fs::remove_dir(&host_dir).unwrap();
        std::fs::create_dir_all(t.root.join("evil")).unwrap();
        std::fs::write(t.root.join("evil").join(&names[0]), b"evil").unwrap();
        std::os::unix::fs::symlink(t.root.join("evil"), &host_dir).unwrap();
        b.sync(now, true);
        assert_eq!(std::fs::read(&a).unwrap(), b"one");
    }

    #[test]
    fn revoke_drops_the_grant_and_its_copy() {
        let t = T::new("revoke");
        let a = t.doc("a.txt", b"one");
        let mut b = t.broker(&[&format!("open {}", a.display())]);
        let now = Instant::now();
        let (dir, names) = picked(b.serve(&open_req(), now));
        let copy = t.host_of(&dir, &names[0]);
        let id = b.live_ids()[0].clone();
        b.revocations();
        assert_eq!(b.live_ids(), std::slice::from_ref(&id));
        let (v, env) = Store::new(&t.data).revoke_any(&id).unwrap();
        assert_eq!(v["kind"], "file");
        assert_eq!(env, None, "a file grant ends no session");
        b.revocations();
        assert!(b.live_ids().is_empty());
        assert!(!copy.exists());
        assert!(!copy.parent().unwrap().exists(), "its folder went with it");
        // a store that cannot be read stops every write-back
        let mut b = t.broker(&[&format!("open {}", a.display())]);
        picked(b.serve(&open_req(), now));
        std::fs::write(store::file_of(&t.data), b"{").unwrap();
        b.revocations();
        assert!(b.live_ids().is_empty());
    }

    #[test]
    fn start_reports_an_interrupted_push_and_shutdown_ends_the_session() {
        let t = T::new("start");
        let st = Store::new(&t.data);
        store::add(
            &st,
            FileGrant {
                id: "fgr-old".into(),
                env: "e1".into(),
                path: t.home.join("Documents/a.txt"),
                mode: "save".into(),
                windows_path: "C:\\users\\vmmate\\Mac Files\\x\\a.txt".into(),
                added_ms: 1,
                pushing: true,
            },
        )
        .unwrap();
        let a = t.doc("b.txt", b"one");
        let mut b = t.broker(&[&format!("open {}", a.display()), "button 0"]);
        b.start();
        assert_eq!(b.panel().alerts.len(), 1);
        assert!(b.panel().alerts[0].contains("Mac Files\\x\\a.txt"));
        assert!(store::all(&st).unwrap().is_empty());
        let now = Instant::now();
        let (dir, names) = picked(b.serve(&open_req(), now));
        // the person agrees to the first write-back ("button 0"); a later change goes at stop
        std::fs::write(t.host_of(&dir, &names[0]), b"two").unwrap();
        b.sync(now, false);
        b.sync(now + DEBOUNCE, false);
        assert_eq!(std::fs::read(&a).unwrap(), b"two");
        std::fs::write(t.host_of(&dir, &names[0]), b"last").unwrap();
        b.shutdown(now + DEBOUNCE);
        assert_eq!(
            std::fs::read(&a).unwrap(),
            b"last",
            "the last change is written back at once"
        );
        assert!(store::all(&st).unwrap().is_empty());
    }

    fn save_req() -> Request {
        Request {
            kind: Kind::Save,
            ..open_req()
        }
    }

    #[test]
    fn write_back_copies_exactly_the_debounced_copy() {
        let t = T::new("bounded");
        let target = t.home.join("Documents/out.txt");
        let mut b = t.broker(&[&format!("save {}", target.display())]);
        let (dir, names) = picked(b.serve(&save_req(), Instant::now()));
        let copy = t.host_of(&dir, &names[0]);
        std::fs::write(&copy, b"abc").unwrap();
        let st = copy_state(&t.env, &copy).unwrap();
        // the guest grows its copy sparse after the debounce judged it: nothing is written
        std::fs::OpenOptions::new()
            .write(true)
            .open(&copy)
            .unwrap()
            .set_len(1 << 40)
            .unwrap();
        let fd = &b.live[0].fd;
        assert!(matches!(
            write_back(&t.env, &copy, fd, st),
            Err(WriteBack::Changed)
        ));
        assert_eq!(std::fs::metadata(&target).unwrap().len(), 0);
        // the state it is in now is written exactly
        std::fs::write(&copy, b"abc").unwrap();
        let st = copy_state(&t.env, &copy).unwrap();
        assert!(write_back(&t.env, &copy, fd, st).is_ok());
        assert_eq!(std::fs::read(&target).unwrap(), b"abc");
    }

    #[test]
    fn a_huge_sparse_copy_is_never_written_back() {
        let t = T::new("huge");
        let target = t.home.join("Documents/out.txt");
        let mut b = t.broker(&[&format!("save {}", target.display())]);
        let (dir, names) = picked(b.serve(&save_req(), Instant::now()));
        let copy = t.host_of(&dir, &names[0]);
        std::fs::File::create(&copy)
            .unwrap()
            .set_len(MAX_WRITE_BACK + 1)
            .unwrap();
        let now = Instant::now();
        b.sync(now, false);
        b.sync(now + Duration::from_secs(3), false);
        assert_eq!(std::fs::metadata(&target).unwrap().len(), 0);
        assert!(
            b.panel().alerts[0].contains("too large"),
            "{:?}",
            b.panel().alerts
        );
    }

    #[test]
    fn a_revoke_during_the_replace_alert_writes_nothing() {
        let t = T::new("revalert");
        let a = t.doc("a.txt", b"one");
        let mut b = t.broker(&[&format!("open {}", a.display()), "button 0"]);
        let now = Instant::now();
        let (dir, names) = picked(b.serve(&open_req(), now));
        let copy = t.host_of(&dir, &names[0]);
        let id = b.live_ids()[0].clone();
        let data = t.data.clone();
        b.panel().on_alert = Some(Box::new(move || {
            let _ = Store::new(&data).revoke_any(&id);
        }));
        std::fs::write(&copy, b"two").unwrap();
        b.sync(now, false);
        b.sync(now + Duration::from_secs(3), false);
        assert_eq!(
            std::fs::read(&a).unwrap(),
            b"one",
            "revoked while the person read the alert"
        );
        assert!(b.live_ids().is_empty());
        assert!(!copy.exists());
    }

    #[test]
    fn a_moved_mac_file_is_judged_where_it_is_now() {
        let t = T::new("moved");
        let target = t.home.join("Documents/out.txt");
        let mut b = t.broker(&[&format!("save {}", target.display())]);
        let (dir, names) = picked(b.serve(&save_req(), Instant::now()));
        std::fs::create_dir_all(t.home.join("Library/LaunchAgents")).unwrap();
        let moved = t.home.join("Library/LaunchAgents/out.txt");
        std::fs::rename(&target, &moved).unwrap();
        std::fs::write(t.host_of(&dir, &names[0]), b"<plist/>").unwrap();
        let now = Instant::now();
        b.sync(now, false);
        b.sync(now + Duration::from_secs(3), false);
        assert_eq!(std::fs::metadata(&moved).unwrap().len(), 0);
        assert!(
            b.panel().alerts[0].contains("Library"),
            "{:?}",
            b.panel().alerts
        );
    }

    #[test]
    fn a_replaced_environment_gets_no_write_back() {
        let t = T::new("replaced");
        let target = t.home.join("Documents/out.txt");
        let mut b = t.broker(&[&format!("save {}", target.display())]);
        let (dir, names) = picked(b.serve(&save_req(), Instant::now()));
        let copy = t.host_of(&dir, &names[0]);
        std::fs::write(&copy, b"old prefix").unwrap();
        // a reset re-clones the prefix; a guest of the new one writes the same Windows path
        std::fs::rename(&t.env, t.env.with_extension("old")).unwrap();
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::write(&copy, b"new prefix").unwrap();
        b.shutdown(Instant::now());
        // never filled: the empty target the panel made is removed at stop, or stays empty
        assert!(std::fs::metadata(&target).map_or(true, |m| m.len() == 0));
    }

    #[test]
    fn an_environment_replaced_during_the_pass_gets_no_write_back() {
        let t = T::new("replacedmid");
        let a = t.doc("a.txt", b"one");
        let mut b = t.broker(&[&format!("open {}", a.display()), "button 0"]);
        let now = Instant::now();
        let (dir, names) = picked(b.serve(&open_req(), now));
        let copy = t.host_of(&dir, &names[0]);
        std::fs::write(&copy, b"two").unwrap();
        // the prefix is swapped while the Replace alert is up (stop gave up waiting); the
        // restored one holds an older copy at the same Windows path
        let (env, c) = (t.env.clone(), copy.clone());
        b.panel().on_alert = Some(Box::new(move || {
            std::fs::rename(&env, env.with_extension("old")).unwrap();
            std::fs::create_dir_all(c.parent().unwrap()).unwrap();
            std::fs::write(&c, b"snapshot").unwrap();
        }));
        b.sync(now, true);
        assert_eq!(b.panel().alerts.len(), 1, "{:?}", b.panel().alerts);
        assert_eq!(std::fs::read(&a).unwrap(), b"one");
        b.sync(now + Duration::from_secs(3), true);
        assert_eq!(std::fs::read(&a).unwrap(), b"one");
    }

    #[test]
    fn the_space_check_counts_the_whole_file() {
        let len = 10 << 20;
        assert!(enough_space(len + SPACE_MARGIN, len));
        // a same-size overwrite still needs every block: the copy is a clone of the Mac file
        assert!(!enough_space(len + SPACE_MARGIN - 1, len));
        assert!(!enough_space(SPACE_MARGIN, len));
        assert!(!enough_space(u64::MAX - 1, u64::MAX));
    }

    #[test]
    fn a_request_the_guest_stopped_waiting_for_gets_no_panel() {
        let t = T::new("stale");
        let a = t.doc("a.txt", b"one");
        let mut b = t.broker(&[&format!("open {}", a.display())]);
        b.prepare().unwrap();
        let mb = b.mailbox();
        let id = "0123456789abcdef";
        let p = mb.join(wire::request_name(id));
        std::fs::write(&p, open_req().encode()).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3))
            .unwrap();
        assert_eq!(b.poll(Instant::now()), 1);
        let r = std::fs::read(mb.join(wire::response_name(id))).unwrap();
        assert_eq!(Response::parse(&r), Some(Response::UseWine));
        assert!(b.panel().shown.is_empty());
        assert!(!mb.join(wire::ack_name(id)).exists());
    }

    #[test]
    fn the_response_names_the_matching_filter() {
        let t = T::new("filter");
        let a = t.doc("a.csv", b"1");
        let mut b = t.broker(&[&format!("open {}", a.display())]);
        let mut r = open_req();
        r.filters = vec![
            vmmate_filewire::Filter {
                name: "Text".into(),
                patterns: vec!["*.txt".into()],
            },
            vmmate_filewire::Filter {
                name: "CSV".into(),
                patterns: vec!["*.csv".into()],
            },
        ];
        r.filter_index = 1;
        match b.serve(&r, Instant::now()) {
            Response::Picked { filter, .. } => assert_eq!(filter, 2),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mailbox_round_trip_and_hostile_entries() {
        let t = T::new("mailbox");
        let a = t.doc("a.txt", b"one");
        let mut b = t.broker(&[&format!("open {}", a.display())]);
        b.prepare().unwrap();
        Broker::<Scripted>::beat(&t.env).unwrap();
        let mb = b.mailbox();
        assert!(mb.join(wire::ALIVE_FILE).is_file());
        let id = "0123456789abcdef";
        std::fs::write(mb.join(wire::request_name(id)), open_req().encode()).unwrap();
        let bad = "fedcba9876543210";
        std::fs::write(mb.join(wire::request_name(bad)), b"\xff garbage").unwrap();
        // a request that is a link to a host file is never read
        let linked = "1111111111111111";
        std::os::unix::fs::symlink(&a, mb.join(wire::request_name(linked))).unwrap();
        std::fs::write(mb.join("req-NOTANID"), b"kind=open\n").unwrap();
        assert_eq!(b.poll(Instant::now()), 3);
        let resp = std::fs::read(mb.join(wire::response_name(id))).unwrap();
        let (_, names) = picked(Response::parse(&resp).unwrap());
        assert_eq!(names, ["a.txt"]);
        assert!(mb.join(wire::ack_name(id)).exists());
        assert!(!mb.join(wire::request_name(id)).exists());
        for other in [bad, linked] {
            let r = std::fs::read(mb.join(wire::response_name(other))).unwrap();
            assert_eq!(Response::parse(&r), Some(Response::UseWine), "{other}");
        }
        // the alive file planted as a link is replaced, not followed
        std::fs::remove_file(mb.join(wire::ALIVE_FILE)).unwrap();
        std::os::unix::fs::symlink(&a, mb.join(wire::ALIVE_FILE)).unwrap();
        Broker::<Scripted>::beat(&t.env).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), b"one");
        // the mailbox swapped for a link: nothing is served through it
        std::fs::remove_dir_all(&mb).unwrap();
        std::os::unix::fs::symlink(t.root.join("home"), &mb).unwrap();
        assert_eq!(b.poll(Instant::now()), 0);
        assert!(Broker::<Scripted>::beat(&t.env).is_err());
    }

    #[test]
    fn a_save_target_goes_again_when_delivery_fails_after_the_pick() {
        let t = T::new("deliverfail");
        // the guest plants its Mac Files folder as a link: the copy's folder cannot be made
        std::os::unix::fs::symlink(&t.root, t.env.join("drive_c/users/vmmate/Mac Files")).unwrap();
        let target = t.home.join("Documents/new.txt");
        let mut b = t.broker(&[&format!("save {}", target.display())]);
        assert_eq!(b.serve(&save_req(), Instant::now()), Response::Cancel);
        assert!(
            b.panel().alerts[0].contains("could not be made"),
            "{:?}",
            b.panel().alerts
        );
        assert!(!target.exists(), "the empty Mac file was removed again");
        assert!(b.live.is_empty());
    }

    #[test]
    fn dialogs_that_end_in_refusals_count_toward_the_limiter() {
        let t = T::new("roundslimit");
        let lines = vec!["open rel.txt"; 9];
        let mut b = t.broker(&lines);
        let now = Instant::now();
        for _ in 0..3 {
            assert_eq!(b.serve(&open_req(), now), Response::Cancel);
        }
        assert_eq!(b.panel().shown.len(), 9);
        assert_eq!(
            b.serve(&open_req(), now + Duration::from_secs(1)),
            Response::Cancel
        );
        assert_eq!(b.panel().shown.len(), 9, "refused without a panel");
    }

    #[test]
    fn stopping_keeps_unagreed_changes_in_windows_without_an_alert() {
        let t = T::new("stopquiet");
        let a = t.doc("a.txt", b"one");
        let gone = t.doc("gone.txt", b"");
        let mut b = t.broker(&[
            &format!("open {}", a.display()),
            &format!("save {}", gone.display()),
        ]);
        let now = Instant::now();
        let (dir, names) = picked(b.serve(&open_req(), now));
        std::fs::write(t.host_of(&dir, &names[0]), b"two").unwrap();
        let (sdir, snames) = picked(b.serve(&save_req(), now));
        std::fs::write(t.host_of(&sdir, &snames[0]), b"saved").unwrap();
        std::fs::remove_file(&gone).unwrap();
        b.shutdown(now);
        assert!(b.panel().alerts.is_empty(), "{:?}", b.panel().alerts);
        assert_eq!(
            std::fs::read(&a).unwrap(),
            b"one",
            "not agreed: kept in Windows"
        );
        assert!(!gone.exists());
        assert_eq!(
            std::fs::read(t.host_of(&dir, &names[0])).unwrap(),
            b"two",
            "the copy stays"
        );
    }

    #[test]
    fn copies_are_settled_out_of_the_guests_reach() {
        use std::os::macos::fs::MetadataExt;
        let t = T::new("flags");
        let a = t.doc("locked.txt", b"locked");
        let src = OwnedFd::from(std::fs::File::open(&a).unwrap());
        // read-only for the owner (the clone keeps it and still gets 0644); macOS 27's
        // fclonefileat refuses a source the owner cannot read (EACCES: the byte copy then, see
        // the next test). Before uchg, which refuses a chmod.
        // SAFETY: src open.
        assert_eq!(unsafe { libc::fchmod(src.as_raw_fd(), 0o400) }, 0);
        let c = CString::new(a.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path; uchg, uappnd and nodump on our own file.
        let set = unsafe {
            libc::chflags(
                c.as_ptr(),
                libc::UF_IMMUTABLE | libc::UF_APPEND | libc::UF_NODUMP,
            )
        };
        assert_eq!(set, 0);
        let dir = t.env.join("drive_c/users/vmmate/d");
        std::fs::create_dir_all(&dir).unwrap();
        let dfd = OwnedFd::from(std::fs::File::open(&dir).unwrap());
        let stage = t.root.join("stage");
        let st = place_copy(&src, &stage, &dfd, "x.txt").unwrap();
        let m = std::fs::symlink_metadata(dir.join("x.txt")).unwrap();
        assert_eq!(
            m.st_flags(),
            libc::UF_NODUMP,
            "uchg and uappnd cleared, other flags kept"
        );
        assert_eq!(m.permissions().mode() & 0o777, 0o644);
        assert_eq!(m.st_nlink(), 1);
        assert_eq!(
            st,
            state_of(
                &fstat(OwnedFd::from(std::fs::File::open(dir.join("x.txt")).unwrap()).as_raw_fd())
                    .unwrap()
            )
        );
        assert_eq!(std::fs::read(dir.join("x.txt")).unwrap(), b"locked");
        assert_eq!(
            std::fs::read_dir(&stage).unwrap().count(),
            0,
            "nothing left in the stage"
        );
        // an entry the guest put at the name is never replaced
        std::fs::write(dir.join("y.txt"), b"guest").unwrap();
        assert!(place_copy(&src, &stage, &dfd, "y.txt").is_err());
        assert_eq!(std::fs::read(dir.join("y.txt")).unwrap(), b"guest");
        assert_eq!(std::fs::read_dir(&stage).unwrap().count(), 0);
        // SAFETY: as above; the fixture's cleanup needs it removable.
        unsafe { libc::chflags(c.as_ptr(), 0) };
    }

    #[test]
    fn a_pick_for_a_guest_that_stopped_waiting_is_cancelled() {
        let t = T::new("guestleft");
        let target = t.home.join("Documents/new.txt");
        let mut b = t.broker(&[&format!("save {}", target.display())]);
        b.prepare().unwrap();
        let id = "0123456789abcdef";
        b.waiting = Some(id.into());
        assert_eq!(b.serve(&save_req(), Instant::now()), Response::Cancel);
        assert!(!target.exists(), "the new Mac file goes again");
        assert!(b.live.is_empty());
        assert!(
            store::ids_of(&b.cfg.store, "e1").unwrap().is_empty(),
            "no grant"
        );

        // while the guest waits (its ack is there) the pick is served
        let a = t.doc("a.txt", b"x");
        let mut b = t.broker(&[&format!("open {}", a.display())]);
        b.prepare().unwrap();
        std::fs::write(t.env.join(wire::MAILBOX_REL).join(wire::ack_name(id)), b"").unwrap();
        b.waiting = Some(id.into());
        picked(b.serve(&open_req(), Instant::now()));
    }

    #[test]
    fn stopping_removes_a_save_target_the_app_never_wrote() {
        let t = T::new("stopempty");
        let never = t.home.join("Documents/never.txt");
        let wrote = t.home.join("Documents/wrote.txt");
        let mut b = t.broker(&[
            &format!("save {}", never.display()),
            &format!("save {}", wrote.display()),
        ]);
        let now = Instant::now();
        picked(b.serve(&save_req(), now));
        let (dir, names) = picked(b.serve(&save_req(), now));
        std::fs::write(t.host_of(&dir, &names[0]), b"").unwrap();
        b.shutdown(now);
        assert!(!never.exists(), "never written: removed");
        assert!(wrote.exists(), "the app saved an empty file: kept");
    }
    fn env_dir_fd(t: &T, sub: &str) -> (PathBuf, OwnedFd) {
        let dir = t.env.join("drive_c/users/vmmate").join(sub);
        std::fs::create_dir_all(&dir).unwrap();
        let fd = OwnedFd::from(std::fs::File::open(&dir).unwrap());
        (dir, fd)
    }

    #[test]
    fn across_volumes_the_copy_is_made_of_bytes_never_over_a_guest_entry() {
        let t = T::new("exdev");
        let a = t.doc("a.txt", b"bytes");
        let src = OwnedFd::from(std::fs::File::open(&a).unwrap());
        let (dir, dfd) = env_dir_fd(&t, "d");
        let stage = t.root.join("stage");
        FORCE_EXDEV.with(|f| f.set(true));
        let st = place_copy(&src, &stage, &dfd, "x.txt");
        std::fs::write(dir.join("y.txt"), b"guest").unwrap();
        let planted = place_copy(&src, &stage, &dfd, "y.txt");
        FORCE_EXDEV.with(|f| f.set(false));
        assert_eq!(st.unwrap().0, 5);
        assert_eq!(std::fs::read(dir.join("x.txt")).unwrap(), b"bytes");
        assert_eq!(
            std::fs::metadata(dir.join("x.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert!(planted.is_err(), "the byte copy's rename is exclusive too");
        assert_eq!(std::fs::read(dir.join("y.txt")).unwrap(), b"guest");
        assert!(!dir.join("y.txt.vmmate-tmp").exists());
        assert_eq!(std::fs::read_dir(&stage).unwrap().count(), 0);
    }

    #[test]
    fn a_stage_that_is_not_the_brokers_own_is_never_used() {
        let t = T::new("stagelink");
        let a = t.doc("a.txt", b"x");
        let src = OwnedFd::from(std::fs::File::open(&a).unwrap());
        let (dir, dfd) = env_dir_fd(&t, "d");
        let elsewhere = t.root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let link = t.root.join("stage-link");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        assert!(open_stage(&link).is_err());
        let open = t.root.join("stage-open");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(open_stage(&open).is_err(), "not private");
        // the copy is still made, of bytes, and nothing lands behind the link
        place_copy(&src, &link, &dfd, "x.txt").unwrap();
        assert_eq!(std::fs::read(dir.join("x.txt")).unwrap(), b"x");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn start_clears_leftover_clones_even_locked_ones() {
        let t = T::new("stageclear");
        let b0 = t.broker(&[]);
        let stage = b0.cfg.stage.clone();
        drop(b0);
        open_stage(&stage).unwrap();
        let left = stage.join("c-left");
        std::fs::write(&left, b"old").unwrap();
        let c = CString::new(left.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path; uchg on our own file.
        let set = unsafe { libc::chflags(c.as_ptr(), libc::UF_IMMUTABLE as _) };
        assert_eq!(set, 0);
        let mut b = t.broker(&[]);
        b.start();
        assert!(!left.exists());
    }

    #[test]
    fn hard_linked_or_locked_clones_are_refused() {
        let t = T::new("settled");
        let a = t.doc("a.txt", b"x");
        let lone = fstat(OwnedFd::from(std::fs::File::open(&a).unwrap()).as_raw_fd()).unwrap();
        assert!(settled_ok(&lone).is_ok());
        let mut nodump = lone;
        nodump.st_flags = libc::UF_NODUMP;
        assert!(settled_ok(&nodump).is_ok(), "other flags are fine");
        for f in [
            libc::SF_IMMUTABLE,
            libc::SF_APPEND,
            libc::UF_IMMUTABLE,
            libc::UF_APPEND,
        ] {
            let mut s = lone;
            s.st_flags = f;
            assert!(settled_ok(&s).is_err(), "{f:x}");
        }
        std::fs::hard_link(&a, t.home.join("Documents/b.txt")).unwrap();
        let linked = fstat(OwnedFd::from(std::fs::File::open(&a).unwrap()).as_raw_fd()).unwrap();
        assert!(settled_ok(&linked).is_err());
        let mut other = lone;
        other.st_uid = lone.st_uid.wrapping_add(1);
        assert!(settled_ok(&other).is_err(), "not ours");
    }

    #[test]
    fn the_byte_copy_fallback_carries_no_flags() {
        use std::os::macos::fs::MetadataExt;
        let t = T::new("byteflags");
        let a = t.doc("locked.txt", b"locked");
        let src = OwnedFd::from(std::fs::File::open(&a).unwrap());
        let c = CString::new(a.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path; uchg and nodump on our own file.
        let set = unsafe { libc::chflags(c.as_ptr(), libc::UF_IMMUTABLE | libc::UF_NODUMP) };
        assert_eq!(set, 0);
        let (dir, dfd) = env_dir_fd(&t, "d");
        FORCE_EXDEV.with(|f| f.set(true));
        let st = place_copy(&src, &t.root.join("stage"), &dfd, "x.txt");
        FORCE_EXDEV.with(|f| f.set(false));
        st.unwrap();
        let m = std::fs::symlink_metadata(dir.join("x.txt")).unwrap();
        assert_eq!(
            m.st_flags(),
            0,
            "a byte copy is the broker's own file: no flags"
        );
        assert_eq!(m.permissions().mode() & 0o777, 0o644);
        assert_eq!(std::fs::read(dir.join("x.txt")).unwrap(), b"locked");
        // SAFETY: as above; the fixture's cleanup needs it removable.
        unsafe { libc::chflags(c.as_ptr(), 0) };
    }
}
