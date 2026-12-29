//! Mapped grants, stage 2 of docs/designs/mac-file-grants.md: a Mac folder (or, read-only, a
//! file) the Windows apps of one environment see as a drive letter or as a folder in their
//! profile, read-only or read-write.
//!
//! The person grants one (`vmmate share add`, at a terminal) or approves an agent's
//! `share_request {kind: "mapped"}`; an agent never does. A grant is kept in
//! `<home>/mapped-grants.json`, outside every environment and profile, bound to its folder's
//! volume and file id: a different folder at the same path, or a volume that is not there, is
//! `suspended` and never followed. What the guest can reach is decided by the profile
//! (`policy::ProfileSpec::grants`), which a session gets once, when it starts; the link
//! (`dosdevices/<x:>` or `drive_c/users/<profile>/<Name>`) only names the place. Revoking ends the
//! environment's sessions at once.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::grants::{
    Asker, Homes, Request, Store, at_terminal, check_rules, new_id, now_ms, open_canonical,
    open_source, read_yes, untrusted_text, valid_env_id,
};

/// One mapped grant.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MappedGrant {
    pub id: String,
    pub env: String,
    /// Canonical path of the folder (or file).
    pub path: PathBuf,
    pub volume: String,
    pub file_id: u64,
    pub is_dir: bool,
    /// Read-write (else read-only).
    pub rw: bool,
    /// "D:".."Y:", or a profile folder name.
    pub mount: String,
    pub added_ms: u64,
    pub via: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct MappedFile {
    grants: Vec<MappedGrant>,
    /// Environments that have held a grant: copies of shared files may sit on C: (a snapshot of
    /// one needs the person's confirmation, design 2.1).
    #[serde(default)]
    tainted: Vec<String>,
}

/// A grant as a session gets it: present and still the folder that was shared.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Active {
    pub path: PathBuf,
    pub rw: bool,
    pub mount: String,
}

/// Where a grant shows in the environment: a drive letter or a profile folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mount {
    Drive(char),
    Folder(String),
}

/// Shell folders a profile folder may not be named after (case-insensitive).
const SHELL_FOLDERS: &[&str] = &[
    "AppData",
    "Application Data",
    "Contacts",
    "Cookies",
    "Desktop",
    "Documents",
    "Downloads",
    "Favorites",
    "Links",
    "Local Settings",
    "Music",
    "My Documents",
    "NetHood",
    "Pictures",
    "PrintHood",
    "Recent",
    "Saved Games",
    "Searches",
    "SendTo",
    "Start Menu",
    "Templates",
    "Videos",
    "Temp",
];

/// Parse and check a mount: a drive letter D..Y (never C:, never a serial port), or a profile
/// folder name `[A-Za-z0-9 ._-]{1,64}` that is no shell folder and not `.`/`..`.
pub fn parse_mount(m: &str) -> Result<Mount> {
    let bad = |why: &str| Err(Error::InvalidArgument(format!("mount {m:?}: {why}")));
    let b = m.as_bytes();
    if b.len() == 2 && b[1] == b':' {
        let c = (b[0] as char).to_ascii_uppercase();
        return if ('D'..='Y').contains(&c) {
            Ok(Mount::Drive(c))
        } else {
            bad("a drive letter from D: to Y:")
        };
    }
    if m.is_empty()
        || m.len() > 64
        || m == "."
        || m == ".."
        || m.starts_with(' ')
        || m.ends_with(' ')
        || m.ends_with('.')
        || !m
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b" ._-".contains(&c))
    {
        return bad("a drive letter, or a folder name of letters, digits, space, . _ -");
    }
    if SHELL_FOLDERS.iter().any(|s| s.eq_ignore_ascii_case(m)) {
        return bad("that is a Windows shell folder");
    }
    Ok(Mount::Folder(m.to_string()))
}

impl Mount {
    /// The link's path relative to the environment directory (`profile`: the profile user's
    /// folder name under drive_c/users).
    pub fn link_rel(&self, profile: &str) -> PathBuf {
        match self {
            Mount::Drive(c) => PathBuf::from(format!("dosdevices/{}:", c.to_ascii_lowercase())),
            Mount::Folder(n) => PathBuf::from("drive_c/users").join(profile).join(n),
        }
    }

    /// How it is compared (case-insensitive: the volume ignores case).
    fn key(&self) -> String {
        match self {
            Mount::Drive(c) => format!("{c}:"),
            Mount::Folder(n) => n.to_ascii_lowercase(),
        }
    }

    /// How it is stored and shown (a folder name keeps its case).
    fn shown(&self) -> String {
        match self {
            Mount::Drive(c) => format!("{c}:"),
            Mount::Folder(n) => n.clone(),
        }
    }
}

fn path_of(st: &Store) -> PathBuf {
    st.home.join("mapped-grants.json")
}

fn load(st: &Store) -> Result<MappedFile> {
    match std::fs::read(path_of(st)) {
        Ok(b) => {
            serde_json::from_slice(&b).map_err(|e| Error::io("parse mapped-grants.json", e.into()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(MappedFile::default()),
        Err(e) => Err(Error::io_path("read", &path_of(st), e)),
    }
}

fn save(st: &Store, f: &MappedFile) -> Result<()> {
    let bytes =
        serde_json::to_vec_pretty(f).map_err(|e| Error::io("serialize mapped grants", e.into()))?;
    crate::policy::write_durable(&path_of(st), &bytes)
}

fn env_exists(st: &Store, env: &str) -> bool {
    valid_env_id(env) && st.home.join("envs").join(format!("{env}.json")).is_file()
}

/// Every mapped grant.
pub fn all(st: &Store) -> Result<Vec<MappedGrant>> {
    Ok(load(st)?.grants)
}

/// Mark environment `env` as holding copies of Mac files (a file dialog's pick: lane
/// file-dialogs), so a snapshot of it needs the person's confirmation as after a mapped grant.
pub(crate) fn taint(st: &Store, env: &str) -> Result<()> {
    st.locked(|| {
        let mut f = load(st)?;
        if !f.tainted.iter().any(|e| e == env) {
            f.tainted.push(env.into());
            save(st, &f)?;
        }
        Ok(())
    })
}

/// Whether environment `env` has ever held a mapped grant.
pub fn tainted(st: &Store, env: &str) -> bool {
    // a store that cannot be read counts as tainted (fails closed)
    load(st).map_or(true, |f| f.tainted.iter().any(|e| e == env))
}

/// The checks of design 2.2 for a mapped grant, for everyone (the strict rules: below the home
/// folder, not ~/Library or a dot folder, or a folder on an external volume; never a vmmate
/// home, keys, a network or case-sensitive volume). A file only read-only.
pub fn check(st: &Store, path: &Path, rw: bool) -> Result<crate::grants::Checked> {
    let (fd, mut c) = open_source(path)?;
    // the data volume's spelling of a home path names the same folder as /Users/...: store the
    // /Users spelling, which is what the sandbox matches (a profile rule in the other spelling
    // matches nothing, review)
    if let Ok(rest) = c.path.strip_prefix("/System/Volumes/Data") {
        let plain = Path::new("/").join(rest);
        if let (Ok((pfd, _)), Ok(id)) = (open_source(&plain), crate::grants::fd_id(&fd))
            && crate::grants::fd_id(&pfd).ok() == Some(id)
        {
            c.path = plain;
        }
    }
    check_rules(&c, Asker::Agent, &Homes::current(&st.home))?;
    if !c.is_dir && rw {
        return Err(Error::PolicyViolation(format!(
            "{} is a file: a file is shared read-only only",
            c.path.display()
        )));
    }
    Ok(c)
}

/// The person adds a mapped grant (CLI, after confirming at a terminal).
pub fn add(
    st: &Store,
    env: &str,
    path: &Path,
    rw: bool,
    mount: &str,
    via: &str,
    shown: &crate::grants::Checked,
) -> Result<MappedGrant> {
    if !env_exists(st, env) {
        return Err(Error::NotFound(format!("environment {env:?}")));
    }
    let m = parse_mount(mount)?;
    let c = check(st, path, rw)?;
    // exactly what the person saw and said yes to: the folder may not have been swapped since
    if c.path != shown.path || c.volume != shown.volume || c.file_id != shown.file_id {
        return Err(Error::PolicyViolation(format!(
            "{} changed since you were asked; not shared",
            shown.path.display()
        )));
    }
    st.locked(|| {
        let mut f = load(st)?;
        if f.grants
            .iter()
            .any(|g| g.env == env && parse_mount(&g.mount).is_ok_and(|x| x.key() == m.key()))
        {
            return Err(Error::InvalidArgument(format!(
                "{mount} is already used in environment {env}"
            )));
        }
        let g = MappedGrant {
            id: new_id("map"),
            env: env.into(),
            path: c.path,
            volume: c.volume,
            file_id: c.file_id,
            is_dir: c.is_dir,
            rw,
            mount: m.shown(),
            added_ms: now_ms(),
            via: via.into(),
        };
        f.grants.push(g.clone());
        if !f.tainted.iter().any(|e| e == env) {
            f.tainted.push(env.into());
        }
        save(st, &f)?;
        Ok(g)
    })
}

/// Look up the environment owning mapped grant `id` without modifying the store.
pub(crate) fn grant_env(st: &Store, id: &str) -> Result<String> {
    load(st)?
        .grants
        .into_iter()
        .find(|g| g.id == id)
        .map(|g| g.env)
        .ok_or_else(|| Error::NotFound(format!("mapped grant {id}")))
}

/// Remove grant `id`; returns its environment (whose sessions must end).
pub fn revoke(st: &Store, id: &str) -> Result<(Value, String)> {
    st.locked(|| {
        let mut f = load(st)?;
        let i = f
            .grants
            .iter()
            .position(|g| g.id == id)
            .ok_or_else(|| Error::NotFound(format!("mapped grant {id}")))?;
        let g = f.grants.remove(i);
        save(st, &f)?;
        Ok((
            json!({"revoked": id, "env": g.env, "path": g.path, "mount": g.mount}),
            g.env,
        ))
    })
}

/// Grants and taint of an environment that is gone.
pub fn forget_env(st: &Store, env: &str) -> Result<()> {
    // what its last session owes is swept now; anything left is dropped with the environment
    pay_sweep(st, env);
    let _ = st.locked(|| {
        let mut f: SweepFile = std::fs::read(sweeps_path(st))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if f.owed.remove(env).is_some()
            | f.tries.remove(env).is_some()
            | f.shown.remove(env).is_some()
        {
            let bytes = serde_json::to_vec_pretty(&f)
                .map_err(|e| Error::io("serialize grant sweeps", e.into()))?;
            crate::policy::write_durable(&sweeps_path(st), &bytes)?;
        }
        Ok(())
    });
    st.locked(|| {
        let mut f = load(st)?;
        let n = (f.grants.len(), f.tainted.len());
        f.grants.retain(|g| g.env != env);
        f.tainted.retain(|e| e != env);
        if (f.grants.len(), f.tainted.len()) != n {
            save(st, &f)?;
        }
        Ok(())
    })
}

/// The grants of `env` a session gets: those whose folder is present and is still the one
/// shared (volume and file id); the rest are suspended and left out.
pub fn active(st: &Store, env: &str) -> Vec<Active> {
    let mut out: Vec<Active> = all(st)
        .unwrap_or_default()
        .into_iter()
        .filter(|g| g.env == env && current(g))
        .map(|g| Active {
            path: g.path,
            rw: g.rw,
            mount: g.mount,
        })
        .collect();
    out.sort_by(|a, b| a.mount.cmp(&b.mount));
    out
}

/// Whether a grant's folder is present and still the one shared. Reaching an absent volume is
/// bounded: `/Volumes/<name>` missing is answered without touching it.
fn current(g: &MappedGrant) -> bool {
    let mut comps = g.path.components();
    if g.path.starts_with("/Volumes") {
        let vol: PathBuf = comps.by_ref().take(3).collect();
        if !vol.is_dir() {
            return false;
        }
    }
    // the stored path opened with no link anywhere on it: a folder or parent swapped for a link
    // (a guest with read-write on an outer grant) ends the grant before anything resolves it
    open_canonical(&g.path).is_ok_and(|(_, c)| c.volume == g.volume && c.file_id == g.file_id)
}

/// An agent asks for a mapped folder for one environment; the person approves.
pub fn request(
    st: &Store,
    env: &str,
    path: &Path,
    rw: bool,
    mount: &str,
    reason: &str,
) -> Result<Request> {
    if !env_exists(st, env) {
        return Err(Error::NotFound(format!("environment {env:?}")));
    }
    let m = parse_mount(mount)?;
    // judged by its spelling first, as a source request (no syscall on an agent's path outside
    // what the rules allow), then the full check; every refusal reads the same
    let refused = || {
        Error::PolicyViolation(format!(
            "{} cannot be asked for: an agent can ask only for an existing folder inside your \
             home folder (not ~/Library or a hidden folder) or on an external volume, without links",
            path.display()
        ))
    };
    if !crate::grants::agent_spelling_ok(path, &Homes::current(&st.home)) {
        return Err(refused());
    }
    let c = check(st, path, rw).map_err(|_| refused())?;
    st.locked(|| {
        st.prune_requests();
        let pending = st.requests()?;
        if let Some(r) = pending.iter().find(|r| {
            r.kind == "mapped"
                && r.env.as_deref() == Some(env)
                && r.mount.as_deref() == Some(&m.key())
        }) {
            return Ok(r.clone());
        }
        if pending.len() >= 8 {
            return Err(Error::Busy(
                "8 share requests are already waiting for the user".into(),
            ));
        }
        let t = now_ms();
        let r = Request {
            id: new_id("req"),
            kind: "mapped".into(),
            asked: path.display().to_string(),
            path: c.path,
            volume: c.volume,
            file_id: c.file_id,
            outputs: false,
            reason: untrusted_text(reason, 500),
            requested_ms: t,
            expires_ms: t + crate::grants::REQUEST_TTL_MS,
            env: Some(env.into()),
            rw,
            mount: Some(m.key()),
            direction: None,
            vendor: None,
        };
        st.write_request(&r)?;
        Ok(r)
    })
}

/// The person approves a mapped request: the folder checked again and still the one asked for.
pub fn approve(st: &Store, r: &Request) -> Result<MappedGrant> {
    let env = r.env.as_deref().unwrap_or("");
    // the folder the request named, as the person saw it: `add` compares it once more
    let asked = crate::grants::Checked {
        path: r.path.clone(),
        volume: r.volume.clone(),
        file_id: r.file_id,
        is_dir: true,
        network: false,
        case_sensitive: false,
        size: 0,
        nlink: 1,
    };
    add(
        st,
        env,
        &r.path,
        r.rw,
        r.mount.as_deref().unwrap_or(""),
        &format!("request {}", r.id),
        &asked,
    )
}

/// What the person is asked before a mapped grant (CLI).
pub fn confirm(
    env: &str,
    path: &Path,
    rw: bool,
    mount: &str,
    reason: Option<&str>,
) -> Result<bool> {
    at_terminal()?;
    eprintln!(
        "{}Let the Windows apps of environment {} {} this Mac {}:\n  {}\nas {}?\n{}Type yes: ",
        match reason {
            Some(r) => format!("An agent asks (its own words, unchecked): \"{r}\"\n"),
            None => String::new(),
        },
        untrusted_text(env, 64),
        if rw { "read and change" } else { "read" },
        if path.is_dir() { "folder" } else { "file" },
        untrusted_text(&path.to_string_lossy(), 4096),
        untrusted_text(mount, 64),
        if rw {
            "Windows apps can create, change and delete files here, including files you might \
             later open or run. An agent driving them can read what they read.\n"
        } else {
            "An agent driving them can read what they read.\n"
        },
    );
    read_yes()
}

/// For `share_list`.
pub fn list(st: &Store) -> Value {
    let v: Vec<Value> = all(st)
        .unwrap_or_default()
        .into_iter()
        .map(|g| {
            let state = if current(&g) { "active" } else { "suspended" };
            json!({"id": g.id, "kind": "mapped", "env": g.env, "path": g.path, "rw": g.rw,
                   "mount": g.mount, "added_ms": g.added_ms, "via": g.via, "state": state})
        })
        .collect();
    json!(v)
}

/// A stable digest of a session's grants (part of what an environment host or warm session
/// was started with).
pub fn fingerprint(a: &[Active]) -> String {
    let mut s = String::new();
    for g in a {
        s.push_str(&format!("{}|{}|{};", g.path.display(), g.rw, g.mount));
    }
    crate::util::sha256_hex(s.as_bytes())
}

/// A grant as `add` records it, without the person's confirmation and the source rules (which
/// refuse the temporary folder).
#[cfg(test)]
pub(crate) fn grant_for_test(st: &Store, env: &str, path: &Path, rw: bool, mount: &str) {
    let (_fd, c) = open_source(path).unwrap();
    let mut f = load(st).unwrap();
    f.grants.push(MappedGrant {
        id: new_id("map"),
        env: env.into(),
        path: c.path,
        volume: c.volume,
        file_id: c.file_id,
        is_dir: c.is_dir,
        rw,
        mount: mount.into(),
        added_ms: 0,
        via: "test".into(),
    });
    save(st, &f).unwrap();
}

/// Whether `link` in the environment is the link of one of its session's `grants`: at the place
/// the grant shows and still pointing at the grant's folder ([`apply_links`] makes it from the
/// same two values). The volume ignores case, so the place does too. Touches only `link` itself
/// (before hygiene the profile folders are the guest's, so [`profile_user`] is not asked).
pub fn link_is_grant(env_dir: &Path, link: &Path, grants: &[Active]) -> bool {
    if grants.is_empty() {
        return false;
    }
    let Ok(target) = std::fs::read_link(link) else {
        return false;
    };
    let same = |a: &Path, b: &Path| {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    };
    grants.iter().any(|g| {
        g.path == target
            && parse_mount(&g.mount).is_ok_and(|m| {
                ["vmmate", "crossover"]
                    .iter()
                    .any(|u| same(&env_dir.join(m.link_rel(u)), link))
            })
    })
}

/// The profile user's folder name in the environment (`vmmate`; older bases `crossover`).
pub fn profile_user(env_dir: &Path) -> &'static str {
    if env_dir.join("drive_c/users/vmmate").is_dir()
        || !env_dir.join("drive_c/users/crossover").is_dir()
    {
        "vmmate"
    } else {
        "crossover"
    }
}

/// Make the links of the session's grants in the stopped environment `env_dir` (link hygiene,
/// run just before, removed every link leaving the environment): `dosdevices/<x:>` or
/// `drive_c/users/<user>/<Name>` -> the grant's folder. Written through descriptors opened
/// without following links (guestfs); what was at the place is removed first (an empty folder
/// hygiene left for a shell folder, or a guest's file), never followed.
pub fn apply_links(env_dir: &Path, grants: &[Active]) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let user = profile_user(env_dir);
    for g in grants {
        let Ok(m) = parse_mount(&g.mount) else {
            continue;
        };
        let rel = m.link_rel(user);
        let link = env_dir.join(&rel);
        let parent = link
            .parent()
            .ok_or_else(|| Error::InvalidArgument("link without a folder".into()))?;
        let dir = crate::guestfs::create_dir_all(env_dir, parent)?;
        let name = link.file_name().unwrap_or_default();
        // only a link or an empty folder is replaced (hygiene leaves an empty folder for a
        // shell folder); anything else at that name is the environment's own data: left alone,
        // and the grant is not linked there (review)
        match std::fs::symlink_metadata(&link) {
            Ok(md) if md.file_type().is_symlink() => {
                crate::guestfs::unlink_in(&dir, &name.to_string_lossy(), &link)?
            }
            Ok(md)
                if md.is_dir()
                    && crate::guestfs::open_sub(&dir, name, &link)?
                        .map(|fd| crate::guestfs::list_at(&fd, &link))
                        .transpose()?
                        .is_some_and(|names| names.is_empty()) =>
            {
                crate::guestfs::remove_tree_at(&dir, name, &link)?
            }
            Ok(_) => {
                eprintln!(
                    "vmmate: {} is in use in the environment: the grant of {} is not linked there",
                    rel.display(),
                    g.path.display()
                );
                continue;
            }
            Err(_) => {}
        }
        let target = std::ffi::CString::new(g.path.as_os_str().as_bytes())
            .map_err(|_| Error::InvalidArgument("NUL in a grant path".into()))?;
        let n = std::ffi::CString::new(name.as_bytes())
            .map_err(|_| Error::InvalidArgument("NUL in a link name".into()))?;
        // SAFETY: dir is an open directory; both strings are NUL-terminated.
        if unsafe { libc::symlinkat(target.as_ptr(), dir.as_raw_fd(), n.as_ptr()) } != 0 {
            return Err(Error::io_path(
                "symlink",
                &link,
                std::io::Error::last_os_error(),
            ));
        }
    }
    Ok(())
}

/// A read-write grant a session may have written to: its folder and the folder's identity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Owed {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SweepFile {
    /// Per environment: when its session started and the read-write grants it had.
    #[serde(default)]
    owed: std::collections::BTreeMap<String, (i64, Vec<Owed>)>,
    /// Per environment: (the owed session's start, incomplete tries).
    #[serde(default)]
    tries: std::collections::BTreeMap<String, (i64, u32)>,
    /// Per environment whose own files the person was shown in the Finder: up to when its drive is
    /// marked ([`mark_drive`]).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    shown: std::collections::BTreeMap<String, i64>,
}

/// Count one more incomplete sweep of the session of `env` that started at `since`.
fn bump_tries(st: &Store, env: &str, since: i64) -> u32 {
    st.locked(|| {
        let mut f: SweepFile = std::fs::read(sweeps_path(st))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let t = f.tries.entry(env.into()).or_insert((since, 0));
        if t.0 != since {
            *t = (since, 0);
        }
        t.1 += 1;
        let n = t.1;
        let bytes = serde_json::to_vec_pretty(&f)
            .map_err(|e| Error::io("serialize grant sweeps", e.into()))?;
        crate::policy::write_durable(&sweeps_path(st), &bytes)?;
        Ok(n)
    })
    // not counted: stays owed
    .unwrap_or(0)
}

fn sweeps_path(st: &Store) -> PathBuf {
    st.home.join("grant-sweeps.json")
}

/// Record that the session of `env` starting now (`since`) owes a quarantine sweep of `grants`
/// when it ends: kept on disk, so a controller that exits or crashes owes it to the next start.
pub fn owe_sweep(st: &Store, env: &str, since: i64, grants: &[Active]) -> Result<()> {
    let mut list = Vec::new();
    for g in grants.iter().filter(|g| g.rw) {
        let (fd, _) = open_canonical(&g.path)?;
        let (dev, ino) = crate::grants::fd_id(&fd)?;
        list.push(Owed {
            path: g.path.clone(),
            dev,
            ino,
        });
    }
    if list.is_empty() {
        return Ok(());
    }
    st.locked(|| {
        let mut f: SweepFile = std::fs::read(sweeps_path(st))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        // an earlier owed sweep keeps its older start
        let e = f.owed.entry(env.into()).or_insert((since, Vec::new()));
        for o in list {
            if !e.1.contains(&o) {
                e.1.push(o);
            }
        }
        let bytes = serde_json::to_vec_pretty(&f)
            .map_err(|e| Error::io("serialize grant sweeps", e.into()))?;
        crate::policy::write_durable(&sweeps_path(st), &bytes)
    })
}

/// The C: drive of environment `env`: a real folder in the environment's own, resolved.
pub fn own_drive(home: &Path, env: &str) -> Option<PathBuf> {
    if env.is_empty() || !env.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let meta = home.join("envs").join(format!("{env}.json"));
    let (_, meta) = crate::apps::read_own(&meta, 1 << 20).ok()?;
    let meta: Value = serde_json::from_slice(&meta).ok()?;
    let dir = PathBuf::from(meta["dir"].as_str()?);
    let real = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    if !dir.is_absolute() || !real(&dir) {
        return None;
    }
    let drive = std::fs::canonicalize(&dir).ok()?.join("drive_c");
    real(&drive).then_some(drive)
}

/// Before the person sees `env`'s own files in the Finder: everything on its drive that macOS would
/// run gets the quarantine mark, so that Gatekeeper asks ([`sweep_tree`]). From then on what changed
/// is marked at every start and end of a session. None: the environment has no drive.
pub fn mark_drive(st: &Store, env: &str) -> Option<std::result::Result<usize, SweepError>> {
    let drive = own_drive(&st.home, env)?;
    let since = now_s() - 2;
    // from the beginning, until this walk is through
    note_shown(st, env, |f| {
        f.shown.entry(env.into()).or_insert(0);
    });
    let r = sweep_drive(st, env, &drive, 0);
    if r.is_ok() {
        note_shown(st, env, |f| {
            f.shown.insert(env.into(), since);
        });
    }
    Some(r)
}

fn note_shown(st: &Store, env: &str, change: impl FnOnce(&mut SweepFile)) {
    let r = st.locked(|| {
        let mut f = read_sweeps(st);
        change(&mut f);
        write_sweeps(st, &f)
    });
    if let Err(e) = r {
        eprintln!("vmmate: environment {env}: the marking of its drive wasn't recorded: {e}");
    }
}

fn sweep_drive(
    st: &Store,
    env: &str,
    drive: &Path,
    since: i64,
) -> std::result::Result<usize, SweepError> {
    // the walk holds a descriptor for every folder still to visit
    // SAFETY: plain process limits, a local buffer.
    unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 && rl.rlim_cur < 10_240 {
            rl.rlim_cur = rl.rlim_max.min(10_240);
            libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
        }
    }
    let (fd, _) = open_canonical(drive).map_err(|e| SweepError::Gone(e.to_string()))?;
    let id = crate::grants::fd_id(&fd).map_err(|e| SweepError::Incomplete(e.to_string()))?;
    sweep_tree(drive, since, id, Some(&active(st, env)))
}

/// Mark what changed on the drive of an environment whose files were shown ([`mark_drive`]).
fn pay_drive(st: &Store, env: &str) {
    let Some(since) = read_sweeps(st).shown.get(env).copied() else {
        return;
    };
    let Some(drive) = own_drive(&st.home, env) else {
        return;
    };
    let next = now_s() - 2;
    match sweep_drive(st, env, &drive, since) {
        Ok(_) => note_shown(st, env, |f| {
            if let Some(t) = f.shown.get_mut(env) {
                *t = next.max(*t);
            }
        }),
        Err(e) => {
            eprintln!("vmmate: environment {env}: not all of its drive was marked: {e}");
        }
    }
}

fn now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn read_sweeps(st: &Store) -> SweepFile {
    std::fs::read(sweeps_path(st))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_sweeps(st: &Store, f: &SweepFile) -> Result<()> {
    let bytes =
        serde_json::to_vec_pretty(f).map_err(|e| Error::io("serialize grant sweeps", e.into()))?;
    crate::policy::write_durable(&sweeps_path(st), &bytes)
}

/// Run the sweep `env` owes; it is cleared only when every grant was walked completely.
/// Returns how many files were quarantined.
pub fn pay_sweep(st: &Store, env: &str) -> usize {
    pay_drive(st, env);
    let owed = std::fs::read(sweeps_path(st))
        .ok()
        .and_then(|b| serde_json::from_slice::<SweepFile>(&b).ok())
        .and_then(|f| f.owed.get(env).cloned());
    let Some((since, grants)) = owed else {
        return 0;
    };
    let mut marked = 0;
    let mut done: Vec<Owed> = Vec::new();
    let mut tries = None::<u32>;
    for g in &grants {
        match quarantine_sweep(&g.path, since, (g.dev, g.ino)) {
            Ok(n) => {
                marked += n;
                done.push(g.clone());
            }
            // the folder is gone or is another one: nothing of it is left to sweep
            Err(SweepError::Gone(_)) => done.push(g.clone()),
            Err(SweepError::Incomplete(e)) => {
                // tried three times: reported and given up (an owed sweep is never carried on
                // with an ever older start, which would quarantine the person's own work)
                // counted once per pay (several grants of one session count as one try)
                let tries = *tries.get_or_insert_with(|| bump_tries(st, env, since));
                if tries >= 3 {
                    eprintln!(
                        "vmmate: environment {env}: the quarantine sweep of {} stays incomplete \
                         ({e}); given up after {tries} tries: look at that folder",
                        g.path.display()
                    );
                    done.push(g.clone());
                } else {
                    eprintln!(
                        "vmmate: environment {env}: the quarantine sweep of {} is incomplete \
                         ({e}); it stays owed",
                        g.path.display()
                    );
                }
            }
        }
    }
    if !done.is_empty() {
        let _ = st.locked(|| {
            let mut f: SweepFile = std::fs::read(sweeps_path(st))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            // only what was swept, of the same session: a session that started meanwhile keeps
            // what it owes (review)
            if let Some(e) = f.owed.get_mut(env)
                && e.0 == since
            {
                e.1.retain(|o| !done.contains(o));
                if e.1.is_empty() {
                    f.owed.remove(env);
                    f.tries.remove(env);
                }
            }
            let bytes = serde_json::to_vec_pretty(&f)
                .map_err(|e| Error::io("serialize grant sweeps", e.into()))?;
            crate::policy::write_durable(&sweeps_path(st), &bytes)
        });
    }
    marked
}

/// Why a sweep did not finish.
#[derive(Debug)]
pub enum SweepError {
    /// The grant's folder is gone or is another folder now: nothing of it is left to sweep.
    Gone(String),
    /// Something could not be done; the rest was.
    Incomplete(String),
}

impl std::fmt::Display for SweepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SweepError::Gone(m) | SweepError::Incomplete(m) => f.write_str(m),
        }
    }
}

/// Run `op` on the open entry `fd`; when the entry refuses it (EACCES, EPERM: a mode without
/// owner write, or the immutable/append flags the guest may set), clear those flags and add owner
/// write, try once more, then put the mode back. The guest's own entries; the controller owns them.
fn with_writable(fd: &std::os::fd::OwnedFd, op: &dyn Fn(libc::c_int) -> bool) -> bool {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    if op(raw) {
        return true;
    }
    if !matches!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EACCES | libc::EPERM)
    ) {
        return false;
    }
    // SAFETY: zeroed stat is a valid out buffer; raw is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `raw` is open; `st` a local out-buffer
    if unsafe { libc::fstat(raw, &mut st) } != 0 {
        return false;
    }
    // a file with other hard links may be the person's own, linked from elsewhere: left as it is
    // (reported by the caller)
    if st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_nlink > 1 {
        return false;
    }
    let locked = libc::UF_IMMUTABLE | libc::UF_APPEND;
    // SAFETY: raw is open; plain flag, mode and ACL changes of the guest's own entry.
    unsafe {
        if st.st_flags & locked != 0 {
            libc::fchflags(raw, st.st_flags & !locked);
        }
        libc::fchmod(raw, (st.st_mode & 0o7777) | 0o200);
    }
    let mut ok = op(raw);
    if !ok {
        // an ACL deny outranks the mode: the entry's ACL goes (it came with the guest's entry;
        // granted folders refuse ACL writes, so the person's own are not reached unless changed)
        clear_acl(raw);
        ok = op(raw);
    }
    // SAFETY: as above; the mode and flags it had
    unsafe {
        libc::fchmod(raw, st.st_mode & 0o7777);
        if st.st_flags & locked != 0 {
            libc::fchflags(raw, st.st_flags);
        }
    }
    ok
}

unsafe extern "C" {
    fn acl_init(count: libc::c_int) -> *mut libc::c_void;
    fn acl_set_fd(fd: libc::c_int, acl: *mut libc::c_void) -> libc::c_int;
    fn acl_free(p: *mut libc::c_void) -> libc::c_int;
}

/// Replace the ACL of the open entry `fd` by an empty one.
fn clear_acl(fd: libc::c_int) {
    // SAFETY: an empty ACL from acl_init, freed once; fd is open.
    unsafe {
        let a = acl_init(0);
        if !a.is_null() {
            acl_set_fd(fd, a);
            acl_free(a);
        }
    }
}

/// Whether `target` (a resolved path) lies in a vmmate home, compared by identity: each of its
/// folders against each home's (device, inode), so no spelling (the data volume's, case) hides it.
fn inside_vmmate_home(target: &Path, homes: &[(u64, u64)]) -> bool {
    use std::os::unix::fs::MetadataExt;
    target
        .ancestors()
        .any(|a| std::fs::metadata(a).is_ok_and(|m| homes.contains(&(m.dev(), m.ino()))))
}

/// After a session, in the read-write grant at `root` (design 2.3), for everything that changed
/// since `since` (seconds since the epoch) or lies below a folder that did (a folder renamed in
/// keeps its children's old times; SBPL sees only a rename's destination, so such a folder can
/// carry what the profile denies creating there):
/// - a file that is executable or has a planted-code name, and a folder with such a name, gets
///   `com.apple.quarantine`, so Gatekeeper asks before a person opens it (a file can be created
///   executable, which the mode deny cannot stop);
/// - a symbolic link that leads into a vmmate home or nowhere (yet) is removed;
/// - a Finder alias flag is cleared;
/// - a file with other hard links is reported (one side may be in the environment).
///
/// The folder is opened without following any link and must still be the grant's (`expect`:
/// device, inode); the walk goes through descriptors (openat, O_NOFOLLOW; a link through O_SYMLINK)
/// and nothing is done by path. An entry the guest made unreadable or unwritable is given its
/// owner's access for the moment it is handled, then its mode back. Anything not done makes the
/// sweep incomplete while everything else is still done.
pub fn quarantine_sweep(
    root: &Path,
    since: i64,
    expect: (u64, u64),
) -> std::result::Result<usize, SweepError> {
    sweep_tree(root, since, expect, None)
}

/// A link on an environment's own drive, judged by its text alone.
#[derive(PartialEq)]
enum OwnLink {
    /// VMMate's: of a shared folder or a Mac font.
    Ours,
    /// To the environment or a shared folder, unless a link on the way leads elsewhere.
    Near,
    Away,
}

fn own_link(drive: &Path, link: &Path, shared: &[Active]) -> OwnLink {
    let (Some(env), Some(parent), Ok(target)) =
        (drive.parent(), link.parent(), std::fs::read_link(link))
    else {
        return OwnLink::Away;
    };
    let font = |rel: &Path| crate::winfonts::host_link_ok(rel, &target);
    if link_is_grant(env, link, shared) || link.strip_prefix(env).is_ok_and(font) {
        return OwnLink::Ours;
    }
    let into = |g: &Active| crate::env::link_stays_inside(&g.path, &g.path, &target);
    let near = crate::env::link_stays_inside(env, parent, &target)
        || (target.is_absolute() && shared.iter().any(into));
    if near { OwnLink::Near } else { OwnLink::Away }
}

/// Whether `name` is Windows code: the Mac opens these with VMMate or not at all, whatever is in
/// them, and Wine maps them, so on an environment's own drive they stay as they are.
fn windows_code(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let code = [
        "exe", "dll", "com", "ocx", "scr", "cpl", "sys", "drv", "ax", "acm",
    ];
    n.rsplit_once('.').is_some_and(|(_, e)| code.contains(&e))
}

/// [`quarantine_sweep`], or with `own` (the environment's shared folders) the same walk over an
/// environment's own drive. There Windows code isn't marked, the Finder's bundle flag (it makes any
/// folder an app) and a chosen "Open with" program go too, and a link stays only when it
/// leads onto this drive, where its target is marked itself, or into a shared folder.
fn sweep_tree(
    root: &Path,
    since: i64,
    expect: (u64, u64),
    own: Option<&[Active]>,
) -> std::result::Result<usize, SweepError> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let c = std::ffi::CString::new(root.as_os_str().as_bytes())
        .map_err(|e| SweepError::Gone(e.to_string()))?;
    const O_NOFOLLOW_ANY: libc::c_int = 0x2000_0000;
    // SAFETY: c is NUL-terminated.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | O_NOFOLLOW_ANY,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        let msg = format!("open: {e}");
        return Err(match e.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => SweepError::Gone(msg),
            _ => SweepError::Incomplete(msg),
        });
    }
    // SAFETY: just opened, owned here.
    let rootfd = unsafe { OwnedFd::from_raw_fd(fd) };
    let id = crate::grants::fd_id(&rootfd).map_err(|e| SweepError::Incomplete(e.to_string()))?;
    if id != expect {
        return Err(SweepError::Gone(
            "the folder is no longer the grant's".into(),
        ));
    }
    let vmmate: Vec<(u64, u64)> = Homes::current(&crate::default_home())
        .vmmate
        .iter()
        .filter_map(|v| std::fs::metadata(v).ok().map(|m| (m.dev(), m.ino())))
        .collect();
    let stamp = || if since > 0 { since } else { now_s() };
    let value = format!("0081;{:08x};vmmate;", stamp());
    let attr = c"com.apple.quarantine";
    let finder = c"com.apple.FinderInfo";
    let open_with = c"com.apple.LaunchServices.OpenWith";
    let planted = |name: &str| {
        let n = name.to_ascii_lowercase();
        crate::policy::PLANTED_SUFFIXES
            .iter()
            .any(|s| n.ends_with(&format!(".{s}")))
            || n == ".envrc"
    };
    let open_at = |dir: &OwnedFd, n: &std::ffi::CStr, extra: libc::c_int, mode: libc::mode_t| {
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | extra;
        // SAFETY: dir open; n NUL-terminated.
        let mut f = unsafe { libc::openat(dir.as_raw_fd(), n.as_ptr(), flags) };
        if f < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EACCES) {
            // ours: owner read (and search, for a folder) for the moment; the mode is put back
            let add = if extra & libc::O_DIRECTORY != 0 {
                0o500
            } else {
                0o400
            };
            // SAFETY: dir open; n NUL-terminated; no link followed.
            unsafe {
                libc::fchmodat(
                    dir.as_raw_fd(),
                    n.as_ptr(),
                    (mode & 0o7777) | add,
                    libc::AT_SYMLINK_NOFOLLOW,
                );
                f = libc::openat(dir.as_raw_fd(), n.as_ptr(), flags);
                if f < 0 {
                    // an ACL deny: cleared through a descriptor that needs no read access
                    let ev = libc::openat(
                        dir.as_raw_fd(),
                        n.as_ptr(),
                        libc::O_EVTONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    );
                    if ev >= 0 {
                        clear_acl(ev);
                        libc::close(ev);
                        f = libc::openat(dir.as_raw_fd(), n.as_ptr(), flags);
                    }
                }
                if f < 0 {
                    libc::fchmodat(
                        dir.as_raw_fd(),
                        n.as_ptr(),
                        mode & 0o7777,
                        libc::AT_SYMLINK_NOFOLLOW,
                    );
                }
            }
        }
        // SAFETY: just opened, owned here.
        (f >= 0).then(|| unsafe { OwnedFd::from_raw_fd(f) })
    };
    // (folder, its path for messages, whether it changed, its mode to put back)
    let mut stack = vec![(rootfd, root.to_path_buf(), false, None::<libc::mode_t>)];
    let (mut marked, mut budget, mut problem) = (0usize, 1_000_000u32, None::<String>);
    // folders whose mode was widened: put back when the whole walk is over, however it ends
    // (paths below them are resolved until then)
    struct PutBack(Vec<(OwnedFd, libc::mode_t)>);
    impl Drop for PutBack {
        fn drop(&mut self) {
            for (fd, m) in self.0.drain(..).rev() {
                // SAFETY: fd open.
                unsafe { libc::fchmod(fd.as_raw_fd(), m) };
            }
        }
    }
    let mut put_back = PutBack(Vec::new());
    while let Some((dir, at, parent_changed, restore)) = stack.pop() {
        if let Some(m) = restore {
            // SAFETY: dir open; a second descriptor of it for the put-back.
            let d = unsafe { libc::dup(dir.as_raw_fd()) };
            if d >= 0 {
                // SAFETY: just made, owned here.
                put_back.0.push((unsafe { OwnedFd::from_raw_fd(d) }, m));
            }
        }
        let names = match crate::guestfs::list_at(&dir, &at) {
            Ok(n) => n,
            Err(e) => {
                problem.get_or_insert(e.to_string());
                continue;
            }
        };
        for n in names {
            budget = budget.saturating_sub(1);
            if budget == 0 {
                return Err(SweepError::Incomplete("more than a million entries".into()));
            }
            // SAFETY: zeroed stat is a valid out buffer; dir open; n NUL-terminated.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: `dir` is open, `n` NUL-terminated, `st` a local out-buffer
            if unsafe {
                libc::fstatat(
                    dir.as_raw_fd(),
                    n.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                problem.get_or_insert(format!("stat: {}", std::io::Error::last_os_error()));
                continue;
            }
            let kind = st.st_mode & libc::S_IFMT;
            let name = String::from_utf8_lossy(n.as_bytes()).into_owned();
            let here = at.join(&name);
            let changed = parent_changed || st.st_ctime >= since;
            // a link of an own drive every time: what it leads to can have changed
            let look = changed || (own.is_some() && kind == libc::S_IFLNK);
            if !look && kind != libc::S_IFDIR {
                continue;
            }
            match kind {
                libc::S_IFLNK => {
                    let place = own.map(|shared| own_link(root, &here, shared));
                    if place == Some(OwnLink::Ours) {
                        continue;
                    }
                    // the decision only follows the link; the removal is of the link itself
                    // (one whose text leads away isn't followed: nothing out there is touched)
                    let away = place == Some(OwnLink::Away);
                    let bad = away
                        || match std::fs::canonicalize(&here) {
                            Ok(t) => match own {
                                None => inside_vmmate_home(&t, &vmmate),
                                Some(shared) => {
                                    !inside_vmmate_home(&t, &[expect])
                                        && !shared.iter().any(|g| t.starts_with(&g.path))
                                }
                            },
                            // leads nowhere (yet)
                            Err(e)
                                if matches!(
                                    e.raw_os_error(),
                                    Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                                ) =>
                            {
                                true
                            }
                            // cannot tell: reported, left
                            Err(e) => {
                                problem.get_or_insert(format!("link {}: {e}", here.display()));
                                false
                            }
                        };
                    if !bad {
                        continue;
                    }
                    // SAFETY: dir open; n NUL-terminated; removes the entry, not its target.
                    let mut gone = unsafe { libc::unlinkat(dir.as_raw_fd(), n.as_ptr(), 0) } == 0;
                    if !gone && let Some(l) = open_at(&dir, &n, libc::O_SYMLINK, st.st_mode) {
                        // an immutable link: its flags cleared through the link itself
                        // SAFETY: l is the link's own descriptor; dir open.
                        unsafe {
                            libc::fchflags(l.as_raw_fd(), 0);
                            gone = libc::unlinkat(dir.as_raw_fd(), n.as_ptr(), 0) == 0;
                        }
                    }
                    if !gone {
                        // a folder without owner write or with flags: made writable for the
                        // moment (with_writable puts it back)
                        gone = with_writable(&dir, &|raw| {
                            // SAFETY: raw is the folder; n NUL-terminated.
                            unsafe { libc::unlinkat(raw, n.as_ptr(), 0) == 0 }
                        });
                    }
                    if gone {
                        eprintln!(
                            "vmmate: removed {} (a link into an environment, off its drive or nowhere)",
                            here.display()
                        );
                    } else {
                        problem.get_or_insert(format!("unlink {}", here.display()));
                    }
                    continue;
                }
                libc::S_IFREG | libc::S_IFDIR => {}
                // sockets, pipes, devices: nothing to open or run
                _ => continue,
            }
            let is_dir = kind == libc::S_IFDIR;
            if own.is_none() && kind == libc::S_IFREG && changed && st.st_nlink > 1 {
                eprintln!(
                    "vmmate: {} has other hard links (one may be in the environment)",
                    here.display()
                );
            }
            let runs = kind == libc::S_IFREG
                && st.st_mode & 0o111 != 0
                && !(own.is_some() && windows_code(&name));
            let wanted = changed && (planted(&name) || runs);
            let extra = if is_dir { libc::O_DIRECTORY } else { 0 };
            let Some(f) = open_at(&dir, &n, extra, st.st_mode) else {
                problem.get_or_insert(format!("open {}", here.display()));
                continue;
            };
            if changed {
                if own.is_some() {
                    let ok = with_writable(&f, &|raw| {
                        // SAFETY: raw open; the name is NUL-terminated.
                        let gone = unsafe { libc::fremovexattr(raw, open_with.as_ptr(), 0) } == 0;
                        gone || std::io::Error::last_os_error().raw_os_error()
                            == Some(libc::ENOATTR)
                    });
                    if !ok {
                        problem.get_or_insert(format!("open-with of {}", here.display()));
                    }
                }
                // a Finder alias flag (kIsAlias, FinderInfo byte 8 bit 0x80) is cleared, on an own
                // drive the bundle flag (kHasBundle, bit 0x20) too
                let flags = if own.is_some() { 0xa0 } else { 0x80 };
                let mut fi = [0u8; 32];
                // SAFETY: f open; fi is a valid buffer.
                let got = unsafe {
                    libc::fgetxattr(
                        f.as_raw_fd(),
                        finder.as_ptr(),
                        fi.as_mut_ptr().cast(),
                        fi.len(),
                        0,
                        0,
                    )
                };
                if got >= 9 && fi[8] & flags != 0 {
                    fi[8] &= !flags;
                    let ok = with_writable(&f, &|raw| {
                        // SAFETY: raw open; fi valid for `got` bytes.
                        unsafe {
                            libc::fsetxattr(
                                raw,
                                finder.as_ptr(),
                                fi.as_ptr().cast(),
                                got as usize,
                                0,
                                0,
                            ) == 0
                        }
                    });
                    if !ok {
                        problem.get_or_insert(format!("alias flag of {}", here.display()));
                    }
                }
            }
            if wanted {
                let ok = with_writable(&f, &|raw| {
                    // SAFETY: raw open; name and value valid for the call.
                    unsafe {
                        libc::fsetxattr(
                            raw,
                            attr.as_ptr(),
                            value.as_ptr().cast(),
                            value.len(),
                            0,
                            0,
                        ) == 0
                    }
                });
                if ok {
                    marked += 1;
                } else {
                    problem.get_or_insert(format!("quarantine {}", here.display()));
                }
            }
            if !is_dir {
                // a file opened only after owner read was added: its mode back
                if st.st_mode & 0o400 == 0 {
                    // SAFETY: f open.
                    unsafe { libc::fchmod(f.as_raw_fd(), st.st_mode & 0o7777) };
                }
                continue;
            }
            let restore = (st.st_mode & 0o500 != 0o500).then_some(st.st_mode & 0o7777);
            stack.push((f, here, changed, restore));
        }
    }
    match problem {
        Some(p) => Err(SweepError::Incomplete(p)),
        None => Ok(marked),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A grant's stored path is opened with no link on it: its folder or a parent swapped for a
    /// link (a guest with read-write on an outer grant) ends the grant, even when the link leads
    /// back to the very folder that was shared.
    #[test]
    fn a_grant_swapped_for_a_link_is_not_current() {
        let root = std::env::temp_dir().join(format!("vmm-mapped-cur-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/Shared")).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let (_fd, c) = open_source(&root.join("a/Shared")).unwrap();
        let g = MappedGrant {
            id: new_id("map"),
            env: "e".into(),
            path: c.path,
            volume: c.volume,
            file_id: c.file_id,
            is_dir: c.is_dir,
            rw: true,
            mount: "D:".into(),
            added_ms: 0,
            via: "test".into(),
        };
        assert!(current(&g));
        std::fs::rename(root.join("a"), root.join("b")).unwrap();
        std::os::unix::fs::symlink(root.join("b"), root.join("a")).unwrap();
        assert!(!current(&g));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn quarantined(p: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid strings; a size query only.
        unsafe {
            libc::getxattr(
                c.as_ptr(),
                c"com.apple.quarantine".as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                libc::XATTR_NOFOLLOW,
            ) > 0
        }
    }

    #[test]
    fn an_apps_own_drive_is_marked_before_the_finder_shows_it() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("vmm-drive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (home, env) = (root.join("home"), root.join("data/e1"));
        let docs = env.join("drive_c/users/vmmate/Documents");
        let app = env.join("drive_c/Program Files/App");
        std::fs::create_dir_all(home.join("envs")).unwrap();
        std::fs::create_dir_all(docs.join("Invoice.app/Contents/MacOS")).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        let st = Store::new(&home);
        assert!(mark_drive(&st, "e1").is_none(), "no such environment");
        assert!(own_drive(&home, "../e1").is_none());
        let meta = json!({"id": "e1", "dir": env});
        std::fs::write(home.join("envs/e1.json"), meta.to_string()).unwrap();
        let program = |p: &Path| {
            std::fs::write(p, b"x").unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        program(&docs.join("Invoice.app/Contents/MacOS/Invoice"));
        program(&docs.join("tool"));
        program(&app.join("app.exe"));
        program(&app.join("app.DLL"));
        program(&app.join("OLD.COM"));
        std::fs::create_dir(docs.join("Folder")).unwrap();
        let setx = |p: &Path, name: &std::ffi::CStr, v: &[u8]| {
            use std::os::unix::ffi::OsStrExt;
            let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
            // SAFETY: valid path, name and value.
            let r = unsafe {
                libc::setxattr(c.as_ptr(), name.as_ptr(), v.as_ptr().cast(), v.len(), 0, 0)
            };
            assert_eq!(r, 0);
        };
        let size = |p: &Path, name: &std::ffi::CStr| {
            use std::os::unix::ffi::OsStrExt;
            let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
            // SAFETY: valid strings; a size query only.
            unsafe { libc::getxattr(c.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) }
        };
        let mut bundle = [0u8; 32];
        bundle[8] = 0x20;
        setx(&docs.join("Folder"), c"com.apple.FinderInfo", &bundle);
        let open_with = c"com.apple.LaunchServices.OpenWith";
        setx(&app.join("app.exe"), open_with, b"x");
        // off the drive (Wine's server folder, say), and nowhere yet
        std::fs::create_dir_all(root.join("server/evil.app")).unwrap();
        symlink(root.join("server/evil.app"), docs.join("Bill.pdf")).unwrap();
        symlink(root.join("server/later.app"), docs.join("Later.pdf")).unwrap();
        // a shared folder's own link, and one into it
        let shared = root.join("Shared");
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        grant_for_test(&st, "e1", &shared, false, "Mine");
        symlink(&shared, docs.parent().unwrap().join("Mine")).unwrap();
        symlink(shared.join("sub"), docs.join("sub")).unwrap();
        std::fs::write(docs.join("a.command"), b"x").unwrap();
        std::fs::write(docs.join("letter.pdf"), b"x").unwrap();
        std::fs::write(app.join("b.command"), b"x").unwrap();
        symlink(app.join("b.command"), docs.join("Invoice.pdf")).unwrap();

        assert!(matches!(mark_drive(&st, "e1"), Some(Ok(5))));
        for p in [
            "Invoice.app",
            "Invoice.app/Contents/MacOS/Invoice",
            "tool",
            "a.command",
        ] {
            assert!(quarantined(&docs.join(p)), "{p}");
        }
        assert!(quarantined(&app.join("b.command")), "what a link reaches");
        assert!(!quarantined(&docs.join("letter.pdf")));
        for p in ["app.exe", "app.DLL", "OLD.COM"] {
            assert!(!quarantined(&app.join(p)), "{p}");
        }
        assert!(size(&app.join("app.exe"), open_with) < 0);
        // macOS drops a FinderInfo of zeros
        assert!(size(&docs.join("Folder"), c"com.apple.FinderInfo") <= 0);
        let link = |p: &str| std::fs::symlink_metadata(docs.join(p)).is_ok();
        assert!(!link("Bill.pdf") && !link("Later.pdf"));
        assert!(link("sub") && link("../Mine"));
        assert!(
            docs.join("Invoice.pdf").exists(),
            "a link inside the drive stays"
        );

        // shown while the app was closed, then a session starts, makes a file and ends; and again
        for name in ["later", "much-later"] {
            pay_sweep(&st, "e1");
            program(&docs.join(name));
            assert!(!quarantined(&docs.join(name)));
            pay_sweep(&st, "e1");
            assert!(quarantined(&docs.join(name)), "{name}");
        }
        // a link that was fine leads off the drive through another one that changed
        symlink(app.join("hop"), docs.join("Hop.pdf")).unwrap();
        symlink(app.join("b.command"), app.join("hop")).unwrap();
        pay_sweep(&st, "e1");
        assert!(link("Hop.pdf"));
        std::fs::remove_file(app.join("hop")).unwrap();
        symlink(root.join("server/evil.app"), app.join("hop")).unwrap();
        pay_sweep(&st, "e1");
        assert!(!link("Hop.pdf"));
        // outside `users`, and in `users` under another spelling (the volume ignores case)
        symlink(root.join("server/evil.app"), app.join("off")).unwrap();
        symlink("/etc/hosts", docs.join("Hosts.pdf")).unwrap();
        let users = env.join("drive_c/users");
        std::fs::rename(&users, env.join("drive_c/Users")).unwrap();
        pay_sweep(&st, "e1");
        assert!(std::fs::symlink_metadata(app.join("off")).is_err());
        assert!(!link("Hosts.pdf"));
        assert!(link("Invoice.pdf") && link("../Mine"));
        forget_env(&st, "e1").unwrap();
        assert!(read_sweeps(&st).shown.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_sweep_reaches_moved_in_folders_and_unreadable_entries() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        // canonical, as a grant's stored path is (the temporary folder's /var is a link)
        let root = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("vmm-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (g, env) = (root.join("g"), root.join("env"));
        std::fs::create_dir_all(&g).unwrap();
        // made in the environment in an earlier session ...
        let p = env.join("p");
        std::fs::create_dir_all(p.join("deep")).unwrap();
        std::fs::write(p.join("deep/run.exe"), b"x").unwrap();
        mode(&p.join("deep/run.exe"), 0o755);
        std::fs::create_dir(p.join("y.app")).unwrap();
        std::fs::write(p.join("ro.exe"), b"x").unwrap();
        mode(&p.join("ro.exe"), 0o555);
        std::fs::write(p.join("frozen.exe"), b"x").unwrap();
        mode(&p.join("frozen.exe"), 0o755);
        {
            use std::os::unix::ffi::OsStrExt;
            let c = std::ffi::CString::new(p.join("frozen.exe").as_os_str().as_bytes()).unwrap();
            // SAFETY: valid path; the owner may set uchg.
            assert_eq!(unsafe { libc::chflags(c.as_ptr(), libc::UF_IMMUTABLE) }, 0);
        }
        std::fs::write(p.join("noread.exe"), b"x").unwrap();
        mode(&p.join("noread.exe"), 0o111);
        std::fs::create_dir(p.join("locked")).unwrap();
        std::fs::write(p.join("locked/t.command"), b"x").unwrap();
        mode(&p.join("locked"), 0o000);
        std::os::unix::fs::symlink(root.join("nowhere"), p.join("dangling")).unwrap();
        std::fs::create_dir(p.join("shut")).unwrap();
        std::os::unix::fs::symlink(root.join("nowhere"), p.join("shut/dl")).unwrap();
        mode(&p.join("shut"), 0o555);
        std::fs::write(p.join("notes.txt"), b"x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2100));
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        // ... and renamed into the grant in this one: only `p` gets a new time
        std::fs::rename(&p, g.join("p")).unwrap();
        let q = g.join("p");
        let (fd, _) = open_source(&g).unwrap();
        let id = crate::grants::fd_id(&fd).unwrap();
        let n = quarantine_sweep(&g, since, id).expect("complete");
        assert!(
            quarantined(&q.join("deep/run.exe")),
            "an executable below a changed folder"
        );
        assert!(quarantined(&q.join("y.app")), "a planted folder name");
        assert!(
            quarantined(&q.join("ro.exe")),
            "an executable without owner write"
        );
        assert!(
            quarantined(&q.join("frozen.exe")),
            "an immutable executable"
        );
        assert!(
            !quarantined(&q.join("notes.txt")),
            "a plain document stays as it is"
        );
        assert!(
            std::fs::symlink_metadata(q.join("dangling")).is_err(),
            "a link to nowhere is removed"
        );
        use std::os::unix::fs::MetadataExt;
        let m = |p: &Path| std::fs::symlink_metadata(p).unwrap().mode() & 0o7777;
        assert_eq!(m(&q.join("ro.exe")), 0o555, "modes are put back");
        assert_eq!(m(&q.join("noread.exe")), 0o111);
        // (reading an xattr needs read permission)
        mode(&q.join("noread.exe"), 0o400);
        assert!(quarantined(&q.join("noread.exe")), "a file nobody may read");
        assert_eq!(m(&q.join("locked")), 0o000);
        assert!(n >= 5);
        // a folder that is not the grant's any more is not walked
        assert!(matches!(
            quarantine_sweep(&g, since, (id.0, id.1 + 1)),
            Err(SweepError::Gone(_))
        ));
        mode(&q.join("locked"), 0o700);
        assert!(
            std::fs::symlink_metadata(q.join("shut/dl")).is_err(),
            "a link in a folder without owner write is removed"
        );
        assert_eq!(m(&q.join("shut")), 0o555, "and the folder's mode put back");
        {
            use std::os::unix::ffi::OsStrExt;
            let c = std::ffi::CString::new(q.join("frozen.exe").as_os_str().as_bytes()).unwrap();
            // SAFETY: valid path; the flags it had are put back by the sweep, cleared for cleanup.
            assert_eq!(unsafe { libc::chflags(c.as_ptr(), 0) }, 0);
        }
        assert!(
            quarantined(&q.join("locked/t.command")),
            "inside a folder made unreadable"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mounts() {
        assert_eq!(parse_mount("d:").unwrap(), Mount::Drive('D'));
        assert_eq!(parse_mount("Y:").unwrap(), Mount::Drive('Y'));
        for bad in [
            "C:",
            "c:",
            "Z:",
            "A:",
            "",
            "..",
            "a/b",
            "x\\y",
            "Desktop",
            "documents",
            " x",
        ] {
            assert!(parse_mount(bad).is_err(), "{bad}");
        }
        assert_eq!(
            parse_mount("Invoices 2026").unwrap(),
            Mount::Folder("Invoices 2026".into())
        );
        assert_eq!(
            Mount::Drive('E').link_rel("vmmate"),
            PathBuf::from("dosdevices/e:")
        );
        assert_eq!(
            Mount::Folder("Shared".into()).link_rel("vmmate"),
            PathBuf::from("drive_c/users/vmmate/Shared")
        );
    }
}
