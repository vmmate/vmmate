// Own (GPL-3.0-or-later): links nothing of the LGPL vmmate-server; runs its binary.
//! Hive snapshots (docs/designs/vmmate-server.md "Hive snapshot"):
//! the controller's side of vmmate-server's read-only image of a base's loaded registry.
//!
//! An environment's vmmate-server parses system.reg, user.reg and userdef.reg at every start
//! (~25-35 ms for a full base) and keeps every key name, value name and value datum in its own
//! heap (~3.4 MiB of a full base's ~8 MiB). A snapshot holds what parsing a base's hives builds,
//! with an index of its strings. The server maps it read-only and shared and:
//! - parses its own hives (they differ from the base's from the start: env_create writes each
//!   environment's machine name into them, hostid.rs), taking every name and datum the
//!   snapshot also holds from the mapping instead of the heap (found through the index and
//!   compared byte for byte, so the parse builds exactly what it builds alone);
//! - or, when its hives are still the base's very texts (a base that keeps its identity), rebuilds
//!   the key tree from the snapshot without parsing.
//!
//! Either way the strings stay in the mapping (clean file pages, one copy for every environment
//! of the base, outside each process's footprint) until written.
//!
//! - **Key.** A snapshot is named by the sha256 of its base's three hive texts (the "hive key",
//!   `crates/vmmate-server` `reg::snap::hive_key`, recomputed here) and of the engine's
//!   l_intl.nls. The controller passes the environment's base's snapshot as a read-only file
//!   (`VMMATE_HIVE_SNAPSHOT`, one `file-read*` literal in the profile): its strings are the
//!   base's, which the environment held when it was cloned.
//! - **Who writes.** Only the controller, into `<home>/cache/hive-snapshot` (0700, outside
//!   every environment's profile), from the output of the engine's
//!   `vmmate-server --hive-snapshot` run under a profile that reads only the engine and gets
//!   the base's hive texts on stdin and nothing else (no file write, no network). The
//!   controller checks that the image's header names the key of the bytes it sent, then writes
//!   it 0444 under a temporary name and renames it into place: a snapshot file never changes
//!   after its rename, and the server validates it anyway.
//! - **When.** For a base the first time one of its environments starts, in the background, for
//!   the next start. At most [`KEEP`] snapshots are kept (oldest removed first; a mapping in
//!   use survives the unlink).

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The variable naming the snapshot to the environment's vmmate-server.
pub const ENV: &str = "VMMATE_HIVE_SNAPSHOT";
/// `VMMATE_HIVE_SNAPSHOTS=0` in the controller's environment: no snapshots used or built.
pub const SWITCH: &str = "VMMATE_HIVE_SNAPSHOTS";
/// The image format this controller asks for (vmmate-server `reg::snap::VERSION`).
pub const FORMAT: u32 = 1;
/// Snapshots kept in the cache.
pub const KEEP: usize = 32;
const HIVES: [&str; 3] = ["system.reg", "userdef.reg", "user.reg"];
const KEY_DOMAIN: &[u8] = b"vmmate hive key v1\0";
const MAX_HIVE: u64 = 256 << 20;
/// Largest image accepted from the builder.
const MAX_IMAGE: usize = 1 << 30;

fn sha(d: &[u8]) -> [u8; 32] {
    let mut h = crate::util::Sha256::default();
    h.update(d);
    h.finish_bytes()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The hive key of three texts (None: absent), as vmmate-server computes it.
pub fn hive_key(texts: [Option<&[u8]>; 3]) -> [u8; 32] {
    let mut h = crate::util::Sha256::default();
    h.update(KEY_DOMAIN);
    for t in texts {
        match t {
            Some(t) => {
                h.update(&[1]);
                h.update(&sha(t));
            }
            None => h.update(&[0]),
        }
    }
    h.finish_bytes()
}

/// A file's identity for the key caches: (device, inode, size, mtime s, mtime ns, ctime ns),
/// or None when absent.
type FileId = Option<(u64, u64, u64, i64, i64, i64)>;

fn file_ids(dir: &Path) -> Option<[FileId; 3]> {
    let mut ids = [None; 3];
    for (i, n) in HIVES.iter().enumerate() {
        match std::fs::symlink_metadata(dir.join(n)) {
            Ok(m) if m.is_file() && m.len() <= MAX_HIVE => {
                ids[i] = Some((
                    m.dev(),
                    m.ino(),
                    m.len(),
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime_nsec(),
                ))
            }
            Ok(_) => return None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(ids)
}

/// The hive texts of `dir` (a link, a non-file or an oversized file: None).
fn read_texts(dir: &Path) -> Option<[Option<Vec<u8>>; 3]> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut out: [Option<Vec<u8>>; 3] = [None, None, None];
    for (i, n) in HIVES.iter().enumerate() {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(n));
        let f = match f {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let m = f.metadata().ok()?;
        if !m.is_file() || m.len() > MAX_HIVE {
            return None;
        }
        let mut b = Vec::with_capacity(m.len() as usize);
        f.take(MAX_HIVE + 1).read_to_end(&mut b).ok()?;
        if b.len() as u64 > MAX_HIVE {
            return None;
        }
        out[i] = Some(b);
    }
    Some(out)
}

/// The hive key of `dir`'s files, cached by their identities.
fn key_of_dir(dir: &Path) -> Option<[u8; 32]> {
    type Cached = (PathBuf, [FileId; 3], [u8; 32]);
    static CACHE: Mutex<Vec<Cached>> = Mutex::new(Vec::new());
    let ids = file_ids(dir)?;
    {
        let c = CACHE.lock().ok()?;
        if let Some((_, _, k)) = c.iter().find(|(d, i, _)| d == dir && *i == ids) {
            return Some(*k);
        }
    }
    let t = read_texts(dir)?;
    // the files must still be those whose identities are cached with the key
    if file_ids(dir)? != ids {
        return None;
    }
    let k = hive_key([t[0].as_deref(), t[1].as_deref(), t[2].as_deref()]);
    let mut c = CACHE.lock().ok()?;
    c.retain(|(d, _, _)| d != dir);
    if c.len() >= 256 {
        c.remove(0);
    }
    c.push((dir.to_path_buf(), ids, k));
    Some(k)
}

/// The engine's identity for snapshots: the sha256 of its `vmmate-server` binary (the parser
/// whose result a snapshot records) and of its l_intl.nls (the subkey order is the casemap's),
/// cached by the two files' identities. Part of a snapshot's name, so engines never share one.
fn engine_id(tools: &Tools) -> Option<[u8; 32]> {
    type Cached = ([FileId; 2], [u8; 32]);
    static CACHE: Mutex<Vec<Cached>> = Mutex::new(Vec::new());
    let id = |p: &Path| -> FileId {
        let m = std::fs::metadata(p).ok()?;
        Some((
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime_nsec(),
        ))
    };
    let ids = [id(&tools.server), id(&tools.nls)];
    if ids.iter().any(Option::is_none) {
        return None;
    }
    if let Some((_, k)) = CACHE.lock().ok()?.iter().find(|(i, _)| *i == ids) {
        return Some(*k);
    }
    let mut h = crate::util::Sha256::default();
    h.update(&sha(&std::fs::read(&tools.server).ok()?));
    h.update(&sha(&std::fs::read(&tools.nls).ok()?));
    let k = h.finish_bytes();
    if [id(&tools.server), id(&tools.nls)] != ids {
        return None;
    }
    let mut c = CACHE.lock().ok()?;
    if c.len() >= 16 {
        c.remove(0);
    }
    c.push((ids, k));
    Some(k)
}

/// Where the snapshots live.
pub fn cache_dir(home: &Path) -> PathBuf {
    home.join("cache/hive-snapshot")
}

fn file_name(key: &[u8; 32], engine: &[u8; 32]) -> String {
    format!("{}-{}-v{FORMAT}.snap", hex(key), &hex(engine)[..16])
}

/// Whether `img` starts like a snapshot of `key` in this format (the server validates the
/// rest).
fn header_ok(img: &[u8], key: &[u8; 32]) -> bool {
    img.len() >= 224
        && &img[0..4] == b"MVHS"
        && img[4..8] == FORMAT.to_le_bytes()
        && img[16..24] == (img.len() as u64).to_le_bytes()
        && img[24..56] == key[..]
}

/// The engine's builder: its vmmate-server and l_intl.nls.
#[derive(Clone, Debug)]
pub struct Tools {
    pub server: PathBuf,
    pub nls: PathBuf,
    /// the engine's install root (all the builder may read)
    pub engine_root: PathBuf,
}

/// The snapshot of the base the environment at `env_dir` was created from (`base_dir`), if
/// one exists; when none does, one is built in the background for the next start. The
/// environment's own hives differ from its base's from the start (env_create gives each its
/// machine name, hostid.rs): its vmmate-server parses them and shares the snapshot's copy of
/// every name and datum they have in common (compared byte for byte); hives still equal to the
/// base's (a base that keeps its identity) are rebuilt from it without a parse.
///
/// No snapshot, used or built, when the engine, the base or the environment resolves onto an
/// external or removable volume, whether `VMMATE_XVOL` is on or off: the builder
/// is a sandbox-exec of the engine's server that neither disclaims nor goes through the
/// external-volume route, so its first open there would make macOS ask about the controller
/// (or the terminal that started it) and block. The environment starts the normal way.
pub fn current(
    home: &Path,
    env_dir: &Path,
    base_dir: Option<&Path>,
    tools: &Tools,
) -> Option<PathBuf> {
    if std::env::var_os(SWITCH).is_some_and(|v| v == "0") {
        return None;
    }
    let base = base_dir?;
    if let Some(p) = external_path(
        &[&tools.server, &tools.nls, &tools.engine_root, base, env_dir],
        crate::xvol::external,
    ) {
        if std::env::var_os("VMMATE_HIVE_SNAPSHOT_LOG").is_some() {
            eprintln!(
                "vmmate: no hive snapshot for {}: {} is on an external volume",
                base.display(),
                p.display()
            );
        }
        return None;
    }
    let key = key_of_dir(base)?;
    let engine = engine_id(tools)?;
    let path = cache_dir(home).join(file_name(&key, &engine));
    if let Ok(m) = std::fs::symlink_metadata(&path)
        && m.is_file()
    {
        let mut head = [0u8; 224];
        let ok = std::fs::File::open(&path)
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head))
            .is_ok();
        if ok
            && &head[0..4] == b"MVHS"
            && head[4..8] == FORMAT.to_le_bytes()
            && head[16..24] == m.len().to_le_bytes()
            && head[24..56] == key[..]
        {
            return Some(crate::policy::real_path(&path));
        }
    }
    schedule(home, base, key, engine, path, tools.clone());
    None
}

/// The first of `paths` whose real path (links resolved) `is_external` holds for.
fn external_path<'a>(paths: &[&'a Path], is_external: impl Fn(&Path) -> bool) -> Option<&'a Path> {
    paths
        .iter()
        .copied()
        .find(|p| is_external(&crate::policy::real_path(p)))
}

/// Build in a background thread (one per snapshot at a time).
/// A base whose hives were refused (or whose build failed) is not tried again by this
/// controller for the same engine: no builder per spawn for a base that cannot have one.
fn schedule(
    home: &Path,
    base: &Path,
    key: [u8; 32],
    engine: [u8; 32],
    path: PathBuf,
    tools: Tools,
) {
    static BUILDING: Mutex<Vec<[u8; 32]>> = Mutex::new(Vec::new());
    static FAILED: Mutex<Vec<([u8; 32], [u8; 32])>> = Mutex::new(Vec::new());
    if FAILED.lock().is_ok_and(|f| f.contains(&(key, engine))) {
        return;
    }
    {
        let Ok(mut b) = BUILDING.lock() else { return };
        if b.contains(&key) {
            return;
        }
        b.push(key);
    }
    let (home, base) = (home.to_path_buf(), base.to_path_buf());
    let spawned = std::thread::Builder::new()
        .name("hive-snapshot".into())
        .spawn(move || {
            if let Err(e) = build(&home, &base, &key, &engine, &path, &tools) {
                // only the builder's own verdicts are remembered: an I/O error, a full disk or a
                // race with a changing base or engine is tried again at the next start
                if e.starts_with(REFUSED)
                    && let Ok(mut f) = FAILED.lock()
                {
                    if f.len() >= 256 {
                        f.remove(0);
                    }
                    f.push((key, engine));
                }
                if std::env::var_os("VMMATE_HIVE_SNAPSHOT_LOG").is_some() {
                    eprintln!("vmmate: hive snapshot for {}: {e}", base.display());
                }
            }
            if let Ok(mut b) = BUILDING.lock() {
                b.retain(|k| *k != key);
            }
        });
    if spawned.is_err()
        && let Ok(mut b) = BUILDING.lock()
    {
        b.retain(|k| *k != key);
    }
}

/// The builder's profile: it reads the engine (its own binary, libraries and l_intl.nls) and
/// nothing else of the person's; no writes, no network.
pub fn builder_profile(tools: &Tools) -> Result<String, String> {
    let q = |p: &Path| -> Result<String, String> {
        let s = crate::policy::real_path(p).to_string_lossy().into_owned();
        if s.contains('"') || s.contains('\\') || s.chars().any(char::is_control) {
            return Err(format!("unusable path {s:?}"));
        }
        Ok(s)
    };
    Ok(format!(
        "(version 1)\n(deny default)\n(import \"system.sb\")\n\
         (allow process-exec (literal \"{}\"))\n\
         (allow file-read* (subpath \"{}\"))\n",
        q(&tools.server)?,
        q(&tools.engine_root)?
    ))
}

/// Run the builder on `texts` (the framed stdin protocol of `vmmate-server --hive-snapshot`)
/// and return its image, checked to name `key`.
pub fn run_builder(
    tools: &Tools,
    texts: &[Option<Vec<u8>>; 3],
    key: &[u8; 32],
) -> Result<Vec<u8>, String> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    // never started on an external volume (`current` already skips): not a
    // verdict on the hives, so not REFUSED
    if let Some(p) = external_path(&[&tools.server, &tools.engine_root], crate::xvol::external) {
        return Err(format!("{} is on an external volume", p.display()));
    }
    let profile = builder_profile(tools)?;
    #[allow(
        clippy::disallowed_methods,
        reason = "our engine's builder under its own deny-default, no-write profile; its input is the base's hives on stdin"
    )]
    let mut c = std::process::Command::new("/usr/bin/sandbox-exec");
    c.arg("-p")
        .arg(&profile)
        .arg(&tools.server)
        .arg("--hive-snapshot")
        .arg(&tools.nls)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::policy::clean_signal_mask(&mut c);
    let mut child = c.spawn().map_err(|e| format!("spawn: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("stdin")?;
    let input: Vec<u8> = {
        let mut v = Vec::new();
        for t in texts {
            match t {
                Some(t) => {
                    v.extend_from_slice(&(t.len() as u64).to_le_bytes());
                    v.extend_from_slice(t);
                }
                None => v.extend_from_slice(&u64::MAX.to_le_bytes()),
            }
        }
        v
    };
    // the builder reads all its input before it writes: feed it from a thread anyway, so a
    // builder that writes early cannot deadlock us
    let feeder = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let mut img = Vec::new();
    let r = child
        .stdout
        .take()
        .ok_or("stdout")?
        .take(MAX_IMAGE as u64 + 1)
        .read_to_end(&mut img);
    let _ = feeder.join();
    let status = child.wait().map_err(|e| format!("wait: {e}"))?;
    r.map_err(|e| format!("read: {e}"))?;
    if !status.success() {
        return Err(format!("{REFUSED}builder: {status}"));
    }
    if img.len() > MAX_IMAGE || !header_ok(&img, key) {
        return Err(format!(
            "{REFUSED}builder output is not a snapshot of these hives"
        ));
    }
    Ok(img)
}

/// The prefix of a build error that is the builder's verdict on these hives (not retried).
const REFUSED: &str = "refused: ";

fn build(
    home: &Path,
    base: &Path,
    key: &[u8; 32],
    engine: &[u8; 32],
    path: &Path,
    tools: &Tools,
) -> Result<(), String> {
    let texts = read_texts(base).ok_or("base hives unreadable")?;
    // the bytes sent are the ones the snapshot is named by
    if hive_key([
        texts[0].as_deref(),
        texts[1].as_deref(),
        texts[2].as_deref(),
    ]) != *key
    {
        return Err("the base's hives changed".into());
    }
    if engine_id(tools).as_ref() != Some(engine) {
        return Err("the engine changed".into());
    }
    let img = run_builder(tools, &texts, key)?;
    store(home, path, &img)
}

/// Write `img` to `path` in the cache: 0444, under a temporary name renamed into place, so a
/// snapshot file is complete and never changes once it has its name; then trim the cache.
pub fn store(home: &Path, path: &Path, img: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    let dir = cache_dir(home);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("cache dir: {e}"))?;
    let m = std::fs::symlink_metadata(&dir).map_err(|e| e.to_string())?;
    // SAFETY: getuid has no preconditions.
    if !m.is_dir() || m.uid() != unsafe { libc::getuid() } {
        return Err("cache dir is not ours".into());
    }
    if m.mode() & 0o077 != 0 {
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let tmp = dir.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        crate::env::new_id()
    ));
    let r = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o444)
            .open(&tmp)?;
        // exactly 0444 whatever the process umask (fchmod on our fd)
        f.set_permissions(std::fs::Permissions::from_mode(0o444))?;
        f.write_all(img)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("store: {e}"));
    }
    trim(&dir);
    Ok(())
}

/// Keep the newest [`KEEP`] snapshots (and no stale temporary file older than an hour).
fn trim(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut snaps: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        let name = e.file_name().to_string_lossy().into_owned();
        let t = m.modified().unwrap_or(now);
        if name.starts_with(".tmp-") {
            if now.duration_since(t).is_ok_and(|d| d.as_secs() > 3600) {
                let _ = std::fs::remove_file(&p);
            }
        } else if name.ends_with(".snap") {
            snaps.push((t, p));
        }
    }
    if snaps.len() > KEEP {
        snaps.sort();
        for (_, p) in &snaps[..snaps.len() - KEEP] {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hive_key_matches_the_server() {
        // pinned in crates/vmmate-server snap_tests.rs too
        let mut h = crate::util::Sha256::default();
        h.update(b"vmmate hive key v1\0");
        h.update(&[0, 0, 0]);
        assert_eq!(hive_key([None, None, None]), h.finish_bytes());
        let mut h = crate::util::Sha256::default();
        h.update(b"vmmate hive key v1\0");
        h.update(&[1]);
        h.update(&sha(b"abc"));
        h.update(&[0, 0]);
        assert_eq!(hive_key([Some(b"abc"), None, None]), h.finish_bytes());
    }

    #[test]
    fn keys_follow_the_files_and_snapshots_are_stored_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("vmmate-hivesnap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let env = home.join("env");
        std::fs::create_dir_all(&env).unwrap();
        std::fs::write(env.join("system.reg"), b"WINE REGISTRY Version 2\n").unwrap();
        let k1 = key_of_dir(&env).unwrap();
        assert_eq!(
            k1,
            hive_key([Some(b"WINE REGISTRY Version 2\n"), None, None])
        );
        std::fs::write(env.join("user.reg"), b"x").unwrap();
        let k2 = key_of_dir(&env).unwrap();
        assert_ne!(k1, k2);
        // a link where a hive should be: no key
        std::os::unix::fs::symlink(env.join("user.reg"), env.join("userdef.reg")).unwrap();
        assert!(key_of_dir(&env).is_none());
        // store: 0444, renamed into place, the cache 0700
        let mut img = vec![0u8; 240];
        img[0..4].copy_from_slice(b"MVHS");
        img[4..8].copy_from_slice(&FORMAT.to_le_bytes());
        img[16..24].copy_from_slice(&240u64.to_le_bytes());
        img[24..56].copy_from_slice(&k2);
        assert!(header_ok(&img, &k2) && !header_ok(&img, &k1));
        let p = cache_dir(&home).join(file_name(&k2, &[7; 32]));
        store(&home, &p, &img).unwrap();
        let m = std::fs::metadata(&p).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o444);
        let d = std::fs::metadata(cache_dir(&home)).unwrap();
        assert_eq!(d.permissions().mode() & 0o777, 0o700);
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// An engine, base or environment that resolves onto an external volume (a
    /// link to one included) means no snapshot, used or built, whatever VMMATE_XVOL says.
    #[test]
    fn an_external_engine_or_prefix_gets_no_snapshot() {
        let d = std::env::temp_dir().join(format!("vmmate-hivesnap-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let ext = d.join("ext");
        let int = d.join("int");
        std::fs::create_dir_all(ext.join("engine")).unwrap();
        std::fs::create_dir_all(int.join("engine")).unwrap();
        std::fs::create_dir_all(int.join("base")).unwrap();
        std::fs::create_dir_all(int.join("env")).unwrap();
        std::os::unix::fs::symlink(ext.join("engine"), int.join("engine-link")).unwrap();
        let ext_real = crate::policy::real_path(&ext);
        let is_ext = |p: &Path| p.starts_with(&ext_real);
        let (engine, base, env) = (int.join("engine"), int.join("base"), int.join("env"));
        assert_eq!(
            external_path(&[&engine, &base, &env], is_ext),
            None,
            "all internal: a snapshot as before"
        );
        let link = int.join("engine-link");
        let on_ext = ext.join("engine");
        for (i, p) in [&link, &on_ext].into_iter().enumerate() {
            let mut paths: [&Path; 3] = [&engine, &base, &env];
            paths[i % 3] = p;
            assert_eq!(external_path(&paths, is_ext), Some(p.as_path()));
        }
        // the real check: this machine's temp folder is internal, so nothing is skipped here
        assert_eq!(
            external_path(&[&engine, &base, &env], crate::xvol::external),
            None
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_builder_profile_reads_only_the_engine() {
        let t = Tools {
            server: "/e/Wine.app/Contents/Resources/wine/bin/vmmate-server".into(),
            nls: "/e/Wine.app/Contents/Resources/wine/share/wine/nls/l_intl.nls".into(),
            engine_root: "/e/Wine.app".into(),
        };
        let p = builder_profile(&t).unwrap();
        assert!(p.contains("(deny default)"));
        assert!(!p.contains("file-write"));
        assert!(!p.contains("network"));
        assert!(p.contains("(allow file-read* (subpath \"/e/Wine.app\"))"));
        let bad = Tools {
            engine_root: "/e/\"x".into(),
            ..t
        };
        assert!(builder_profile(&bad).is_err());
    }
}
