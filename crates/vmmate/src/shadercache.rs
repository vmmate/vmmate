//! The persistent Metal shader and pipeline cache per (app, engine, GPU).
//!
//! Metal keeps its compiler caches in the environment (`policy::MetalCache`), so
//! every fresh environment compiled every shader again (~90-220 ms each, pipelines as much
//! again: FFXIV's first minutes spend most of their frame time there). This module keeps
//! one cache per (sha256 of the launched exe, engine identity, GPU) outside environments:
//!
//! - **Store:** `~/.vmmate/cache/shaders/<app>/<engine>/<gpu>/tree/` holds a verified copy
//!   of Metal's own cache tree (`<bundle id>/com.apple.metal/<version>/{libraries,
//!   functions}.{list,data}`, or `com.apple.metal/...` at the top for a process without a
//!   bundle identifier: the loader since engine patch 0161), written only by the
//!   controller. Nothing in a sandbox can
//!   reach it: the profiles give environments no access outside themselves.
//! - **Seed (launch):** an environment whose Metal cache is still empty gets a
//!   copy-on-write clone of the store's tree (one `clonefile`, no bytes copied). The app
//!   reads and extends its private clone; the store never changes under it (the read-only
//!   view of the decision: Metal needs a writable cache directory, and a clone is one
//!   that cannot write back).
//! - **Promote (stop, destroy):** if the environment's cache grew and only this app (by
//!   exe hash) ran in it since it was seeded or empty, the controller clones the tree into
//!   a private staging directory (the app is stopped; the copy cannot change while it is
//!   checked), verifies it and swaps it in atomically. Anything it does not recognise
//!   fails the promotion (fail closed); one app's entries never reach another app's cache.
//!
//! Verification (each entry, not just the files), from the container format Metal uses
//! for both caches, observed on macOS 27 (`*.list`: a 32-byte header digest, a 32-bit tag
//! that differs per cache and process identity, an entry count, then per entry
//! `len u64, offset u64, key [u8; 32], kind u64`; `*.data`: per record
//! `sha256(body) [u8; 32], key [u8; 32], body`). Kind 0 is a record in the data file; kind 1
//! (seen on macOS 27.2 when a function is compiled again) removes
//! an earlier record: no length, `offset` = the removed record's ordinal among the list's
//! records (removals not counted), the same key; the replacement follows as a new record.
//! The list is exactly header + entries, every removal names an earlier record still in
//! place under its own key, any other kind is refused; every record lies inside the data
//! file with room for its header, and every record still in place at the end repeats its
//! key, hashes to its digest and overlaps no other (a removed record's space is reused by
//! later ones, so its bytes are not checked); library bodies are metallibs
//! ("MTLB") whose own size field matches, or (macOS 27.2) version 1 library records whose
//! sections tile the body exactly and whose code section is a whole bitcode wrapper
//! (`library_record_v1`). Only regular files and directories with the expected names,
//! no links, bounded sizes. What it cannot prove is that a body is what the compiler
//! would produce for the key's source: a poisoned entry would only ever reach the same
//! app's later runs (which could feed Metal the same bytes directly), never another app.
//!
//! **Scope (fix-ctl, review S2).** That last argument holds only inside one environment. The
//! taint check sees only what the controller launched; a DLL next to the exe (`dinput8.dll`,
//! `version.dll`), a process the app starts itself, a Run key or a service compile into the same
//! cache unseen. So a store shared by every environment let one environment's guest (a modded or
//! malicious copy of a popular exe) plant library and function binaries and pipeline manifest
//! entries that a clean install of the same exe in another environment then ran on its own
//! buffers and render targets. An HMAC like the x86 code cache's (`tcfile`) does not help here:
//! the store is the controller's, out of every guest's reach; the poison arrives *through* an
//! honest promotion. So entries are keyed by [`Scope`]: by default the environment itself
//! (`<store>/env/<id>/...`: the same environment's later launches, the `stop`/`launch` round
//! trips and the pipeline-manifest prewarm keep their benefit; nothing crosses to another
//! environment). `VMMATE_SHADER_CACHE_SCOPE=shared` in the controller's own environment (the
//! person or a bench lane vouching for every environment on this Mac, never reachable from a
//! guest) restores one store per (app, engine, GPU) across environments (`<store>/shared/...`).
//! Entries of destroyed environments and of the old unscoped layout are removed
//! ([`sweep_store`]).

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::Serialize;

/// Under the vmmate home.
pub const STORE_DIR: &str = "cache/shaders";
const LIST_HEADER: usize = 44;
const LIST_ENTRY: usize = 56;
/// A list entry's last field: a record in the data file, or the removal of an earlier one.
const KIND_RECORD: u64 = 0;
const KIND_REMOVAL: u64 = 1;
/// Largest tree promoted (all files).
const MAX_TREE_BYTES: u64 = 2 << 30;
/// Most entries in one container.
const MAX_ENTRIES: usize = 1 << 20;
/// Metal's sub-caches this module promotes; the others (`com.apple.metalfe`: the
/// compiler's module cache, rebuilt once per environment; `com.apple.gpuarchiver`) are
/// left out of the store.
const KEEP: &str = "com.apple.metal";
const DROP: [&str; 2] = ["com.apple.metalfe", "com.apple.gpuarchiver"];

/// Which environments share a store entry (see the module doc's "Scope").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// One environment (its id): the default.
    Env(String),
    /// Every environment of this controller: only when the controller is told so
    /// (`VMMATE_SHADER_CACHE_SCOPE=shared`).
    Shared,
}

/// The scope directories under the store.
const SCOPE_ENV: &str = "env";
const SCOPE_SHARED: &str = "shared";

impl Scope {
    /// `VMMATE_SHADER_CACHE_SCOPE=shared` in the controller's environment.
    pub fn shared_from_env() -> bool {
        std::env::var("VMMATE_SHADER_CACHE_SCOPE").is_ok_and(|v| v == "shared")
    }

    /// The scope of environment `id`: the shared store when the controller was told so
    /// (`shared_from_env`, read once when the runtime opens), else the environment itself.
    pub fn for_env(id: &str, shared: bool) -> Scope {
        if shared {
            Scope::Shared
        } else {
            Scope::Env(id.to_string())
        }
    }

    /// `<home>/cache/shaders/env/<id>` or `<home>/cache/shaders/shared`.
    pub fn dir(&self, home: &Path) -> PathBuf {
        let store = home.join(STORE_DIR);
        match self {
            Scope::Env(id) => store.join(SCOPE_ENV).join(env_dir_name(id)),
            Scope::Shared => store.join(SCOPE_SHARED),
        }
    }
}

/// An environment id as one directory name: as it is when it is a plain id (16 hex digits),
/// else a hash of it (never a path separator or `..`).
fn env_dir_name(id: &str) -> String {
    if !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        id.to_string()
    } else {
        format!("h-{}", &crate::util::sha256_hex(id.as_bytes())[..32])
    }
}

/// Remove store entries no live environment can use: the unscoped layout of earlier builds
/// (shared by every environment, so possibly poisoned) and the scopes of environments that no
/// longer exist (`live`: the ids of the environments on this Mac). Returns how many were
/// removed. Only directories the controller wrote are here; links are removed, never followed.
pub fn sweep_store(home: &Path, live: &std::collections::HashSet<String>) -> usize {
    let store = home.join(STORE_DIR);
    let Ok(rd) = std::fs::read_dir(&store) else {
        return 0;
    };
    let rm = |p: &Path| {
        let ok = match std::fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(p).is_ok(),
            Ok(_) => std::fs::remove_file(p).is_ok(),
            Err(_) => false,
        };
        usize::from(ok)
    };
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name();
        match name.to_str() {
            Some(SCOPE_SHARED) => {}
            Some(SCOPE_ENV) => {
                let keep: std::collections::HashSet<String> =
                    live.iter().map(|id| env_dir_name(id)).collect();
                for s in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
                    if !s.file_name().to_str().is_some_and(|n| keep.contains(n)) {
                        n += rm(&s.path());
                    }
                }
            }
            // the unscoped layout (<app>/<engine>/<gpu>, <app>/pipelines.vpm) and anything else
            _ => n += rm(&e.path()),
        }
    }
    n
}

/// What a cache belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    /// sha256 (hex) of the launched executable.
    pub app: String,
    /// The engine install's identity (`Runtime::engine_identity`: path, inodes, sizes and
    /// mtimes of its Rosetta-translated binaries, winemagic.so included, so an executor
    /// or translator change starts a new cache).
    pub engine: String,
    /// The GPU (`gpuid::native` line, hashed).
    pub gpu: String,
    /// Which environments share the entry.
    pub scope: Scope,
}

impl Key {
    /// The store entry: `<scope dir>/<app>/<engine>/<gpu>` (`Scope::dir`).
    pub fn dir(&self, home: &Path) -> PathBuf {
        let cut = |s: &str| s.chars().take(32).collect::<String>();
        self.scope
            .dir(home)
            .join(cut(&self.app))
            .join(cut(&self.engine))
            .join(cut(&self.gpu))
    }
}

/// The GPU part of the key.
pub fn gpu_key() -> String {
    let line = crate::gpuid::native().map_or_else(|| "unknown".to_string(), |g| g.line());
    crate::util::sha256_hex(line.as_bytes())[..16].to_string()
}

/// What a promotion found.
#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
pub struct Stats {
    pub containers: usize,
    pub entries: usize,
    pub bytes: u64,
}

fn is_bundle_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 128
        && !n.starts_with('.')
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_version_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 32 && n.bytes().all(|b| b.is_ascii_digit() || b == b'_')
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// A whole metallib: "MTLB" and its own size field (at 16) equal to the body's length.
fn is_metallib(body: &[u8]) -> bool {
    body.get(..4) == Some(b"MTLB".as_slice()) && u64_at(body, 16) == Some(body.len() as u64)
}

/// Sections of a version 1 library record (the header's (offset, length) pairs).
const LIB_V1_SECTIONS: usize = 12;
const LIB_V1_HEADER: usize = 8 + 8 * LIB_V1_SECTIONS;
/// The section holding the compiled library: `u32 n`, then n bytes of LLVM's bitcode
/// wrapper (magic 0x0B17C0DE, version, offset, size, cpu type) around the AIR bitcode.
const LIB_V1_CODE: usize = 4;

/// macOS 27.2's other library record body (the `libraries` cache since that release):
/// `u64 1`, then 12 pairs `(offset u32, length u32)`; a section is
/// absent as (0, 0), the others follow the header back to back in order and end exactly at
/// the body's end (so none overlaps the header or another, and nothing trails). Seen: a
/// compile log, reflection, the function names, the code, the library name
/// ("default.metallib") and four small fields. The code section must be a whole bitcode
/// wrapper whose bitcode lies inside it and starts "BC\xC0\xDE". Anything else is refused.
fn library_record_v1(body: &[u8]) -> Result<(), &'static str> {
    if u64_at(body, 0) != Some(1) {
        return Err("version");
    }
    if body.len() < LIB_V1_HEADER {
        return Err("shorter than its header");
    }
    let mut at = LIB_V1_HEADER;
    let mut code = None;
    for s in 0..LIB_V1_SECTIONS {
        let (off, len) = (
            u32_at(body, 8 + 8 * s).ok_or("header")? as usize,
            u32_at(body, 12 + 8 * s).ok_or("header")? as usize,
        );
        if (off, len) == (0, 0) {
            continue;
        }
        if off != at {
            return Err("sections not back to back after the header");
        }
        at = off.checked_add(len).ok_or("section length")?;
        if at > body.len() {
            return Err("section past the end");
        }
        if s == LIB_V1_CODE {
            code = Some(&body[off..at]);
        }
    }
    if at != body.len() {
        return Err("bytes after the last section");
    }
    let code = code.ok_or("no code section")?;
    let n = u32_at(code, 0).ok_or("code size")? as usize;
    let w = code.get(4..).ok_or("code size")?;
    if n != w.len() {
        return Err("code size");
    }
    if u32_at(w, 0) != Some(0x0B17_C0DE) || u32_at(w, 4) != Some(0) {
        return Err("code is not a bitcode wrapper");
    }
    let (bo, bs) = (
        u32_at(w, 8).ok_or("bitcode wrapper")? as usize,
        u32_at(w, 12).ok_or("bitcode wrapper")? as usize,
    );
    let bc = bo
        .checked_add(bs)
        .filter(|_| bo >= 20)
        .and_then(|end| w.get(bo..end))
        .ok_or("bitcode outside its wrapper")?;
    if bc.get(..4) != Some(b"BC\xC0\xDE".as_slice()) {
        return Err("not bitcode");
    }
    Ok(())
}

/// Verifies one container (`list` + `data`, see the module docs); returns how many records
/// it holds (those not removed).
///
/// Two passes: the list's entries first (kinds, removals), then every record still in place
/// at the end of the list. A removed record is dead: Metal reuses its space in the data file
/// (seen on macOS 27.2: later records written over removed ones), so only its span is
/// checked (inside the data file, room for a header); the records in place must each verify
/// and must not overlap one another.
pub fn verify_container(list: &[u8], data: &[u8], libraries: bool) -> Result<usize, String> {
    // The tag at 32 identifies the cache (it differs between processes, e.g. an arm64
    // tool and the Rosetta wine loader); Metal checks it, so it is left as it is.
    u32_at(list, 32).ok_or("list shorter than its header")?;
    // The header's count can lag the entries appended after it (seen 0 for 491 entries
    // in a cache whose process was killed): every whole entry in the file is checked.
    let counted = u32_at(list, 36).ok_or("list header")? as usize;
    let body = list.len().checked_sub(LIST_HEADER).ok_or("list header")?;
    let count = body / LIST_ENTRY;
    if count > MAX_ENTRIES || !body.is_multiple_of(LIST_ENTRY) || counted > count {
        return Err(format!(
            "list of {} bytes for {counted} entries",
            list.len()
        ));
    }
    let bad = |i: usize, what: &str| format!("entry {i}: {what}");
    // Records in list order: (entry, length, offset, key, not removed). A removal names one
    // by its ordinal here (removals are not counted).
    let mut records: Vec<(usize, u64, u64, &[u8], bool)> = Vec::with_capacity(count);
    for i in 0..count {
        let e = LIST_HEADER + i * LIST_ENTRY;
        let len = u64_at(list, e).ok_or_else(|| bad(i, "length"))?;
        let off = u64_at(list, e + 8).ok_or_else(|| bad(i, "offset"))?;
        let key = &list[e + 16..e + 48];
        match u64_at(list, e + 48).ok_or_else(|| bad(i, "kind"))? {
            KIND_RECORD => records.push((i, len, off, key, true)),
            KIND_REMOVAL => {
                // macOS 27.2: a record replaced (recompiled) is removed by an entry of no
                // length naming it by ordinal; its replacement follows as a new record.
                // It must name an earlier record still in place, under the same key.
                if len != 0 {
                    return Err(bad(i, "removal with a length"));
                }
                match usize::try_from(off).ok().and_then(|o| records.get_mut(o)) {
                    Some((_, _, _, k, live)) if *live && *k == key => *live = false,
                    Some(_) => {
                        return Err(bad(i, "removal of a record not in place under its key"));
                    }
                    None => return Err(bad(i, "removal of a record not before it")),
                }
            }
            k => return Err(bad(i, &format!("unknown kind {k:#x}"))),
        }
    }
    // The records in place at the end of the list: each whole, and none overlapping another.
    let mut spans = Vec::with_capacity(records.len());
    for &(i, len, off, key, live) in &records {
        // Every record, removed or not, lies inside the data file with room for its header
        // (Metal may read an entry before the removal that follows it); only a record in
        // place is checked further.
        let (off, len) = (
            usize::try_from(off).map_err(|_| bad(i, "offset"))?,
            usize::try_from(len).map_err(|_| bad(i, "length"))?,
        );
        let end = off
            .checked_add(len)
            .filter(|&end| end <= data.len())
            .ok_or_else(|| bad(i, "record outside the data file"))?;
        let rec = &data[off..end];
        if rec.len() < 64 {
            return Err(bad(i, "record shorter than its header"));
        }
        if !live {
            continue;
        }
        let (digest, rkey, body) = (&rec[..32], &rec[32..64], &rec[64..]);
        if rkey != key {
            return Err(bad(i, "record key differs from the list"));
        }
        if crate::util::sha256(body).as_slice() != digest {
            return Err(bad(i, "record digest mismatch"));
        }
        if libraries && !is_metallib(body) {
            library_record_v1(body).map_err(|e| {
                bad(
                    i,
                    &format!(
                        "library record is neither a whole metallib nor a version 1 record: {e}"
                    ),
                )
            })?;
        }
        spans.push((off, end, i));
    }
    spans.sort_unstable();
    if let Some(w) = spans.windows(2).find(|w| w[1].0 < w[0].1) {
        return Err(bad(w[1].2, &format!("record overlaps entry {}'s", w[0].2)));
    }
    Ok(spans.len())
}

/// A directory's entries (name, metadata without following links, path), at most 64.
fn cache_entries(d: &Path) -> Result<Vec<(String, std::fs::Metadata, PathBuf)>, String> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(d).map_err(|e| format!("{}: {e}", d.display()))? {
        let e = e.map_err(|e| format!("{}: {e}", d.display()))?;
        let p = e.path();
        let m = std::fs::symlink_metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        let name = e
            .file_name()
            .into_string()
            .map_err(|_| format!("non-UTF-8 name in {}", d.display()))?;
        v.push((name, m, p));
        if v.len() > 64 {
            return Err(format!("too many entries in {}", d.display()));
        }
    }
    Ok(v)
}

/// Whether a name is one of Metal's sub-caches (kept or dropped).
fn is_sub_cache(name: &str) -> bool {
    name == KEEP || DROP.contains(&name)
}

/// Verifies a Metal cache tree in place (a private copy: nothing else may write it) and
/// removes the sub-caches the store does not keep. Errors name what was not recognised.
///
/// Two layouts: `<bundle id>/com.apple.metal/...` for a process with a bundle identifier, and
/// `com.apple.metal/...` at the top for one without (the loader since engine patch
/// 0161: CoreAudio asked TCC about the microphone in every process that had one). A tree may
/// hold both (a store entry made before that change, extended after it).
pub fn verify_tree(tree: &Path) -> Result<Stats, String> {
    let mut st = Stats::default();
    for (name, m, p) in cache_entries(tree)? {
        if is_sub_cache(&name) {
            verify_sub_cache("", &name, &m, &p, &mut st)?;
            continue;
        }
        if !m.is_dir() || !is_bundle_name(&name) {
            return Err(format!("unexpected {name:?} at the top"));
        }
        for (sub, m, sp) in cache_entries(&p)? {
            verify_sub_cache(&format!("{name}/"), &sub, &m, &sp, &mut st)?;
        }
    }
    Ok(st)
}

/// One entry of a bundle directory (or of the top, `at` empty): a dropped sub-cache is
/// removed, the kept one verified, anything else refused.
fn verify_sub_cache(
    at: &str,
    name: &str,
    m: &std::fs::Metadata,
    p: &Path,
    st: &mut Stats,
) -> Result<(), String> {
    if DROP.contains(&name) && !m.file_type().is_symlink() {
        return if m.is_dir() {
            std::fs::remove_dir_all(p)
        } else {
            std::fs::remove_file(p)
        }
        .map_err(|e| format!("{}: {e}", p.display()));
    }
    if name != KEEP || !m.is_dir() {
        return Err(format!("unexpected {at}{name}"));
    }
    for (ver, m, vp) in cache_entries(p)? {
        if !m.is_dir() || !is_version_name(&ver) {
            return Err(format!("unexpected {at}{KEEP}/{ver}"));
        }
        let mut files = std::collections::BTreeMap::new();
        for (f, m, fp) in cache_entries(&vp)? {
            let known = matches!(
                f.as_str(),
                "libraries.list" | "libraries.data" | "functions.list" | "functions.data"
            );
            if !known || !m.is_file() || m.nlink() != 1 {
                return Err(format!("unexpected {at}{KEEP}/{ver}/{f}"));
            }
            st.bytes += m.len();
            if st.bytes > MAX_TREE_BYTES {
                return Err("cache larger than the store takes".into());
            }
            files.insert(f, fp);
        }
        for kind in ["libraries", "functions"] {
            let (l, d) = (
                files.get(&format!("{kind}.list")),
                files.get(&format!("{kind}.data")),
            );
            match (l, d) {
                (None, None) => {}
                (Some(l), Some(d)) => {
                    let read =
                        |p: &PathBuf| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
                    st.entries += verify_container(&read(l)?, &read(d)?, kind == "libraries")
                        .map_err(|e| format!("{at}{KEEP}/{ver}/{kind}: {e}"))?;
                    st.containers += 1;
                }
                _ => return Err(format!("{at}{KEEP}/{ver}/{kind}: half a pair")),
            }
        }
    }
    Ok(())
}

/// Whether the environment's Metal cache `env_cache` holds any regular file (recursively),
/// read through descriptors that never follow a link (`guestfs`): its processes may be live
/// (a launch adopting a pre-booted session). A missing cache holds nothing; one that cannot be
/// opened as a directory (a link planted in its place) counts as holding files, so the
/// launch's cache is not promoted from it.
pub fn has_files(env_cache: &Path) -> bool {
    let Ok(root) = cache_root(env_cache) else {
        return true;
    };
    if std::fs::symlink_metadata(env_cache).is_err() {
        return false;
    }
    match crate::guestfs::open_dir(root, env_cache) {
        Ok(d) => crate::guestfs::has_files_at(&d, env_cache).unwrap_or(true),
        Err(_) => true,
    }
}

/// The names in the open manifest directory (at most 4096), read through its descriptor:
/// never another directory a link swapped in after it was opened.
pub(crate) fn names_at(dir: &std::os::fd::OwnedFd, shown: &Path) -> Result<Vec<String>, String> {
    Ok(crate::guestfs::list_at_max(dir, shown, 4096)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter_map(|n| n.into_string().ok())
        .collect())
}

/// Size and mtime of every container list file under `tree`: what changes when Metal
/// adds entries (a promotion is skipped while it is the one already stored). Read through
/// descriptors that never follow a link (`fingerprint_at`); "" when `tree` is no directory.
#[cfg(test)]
fn fingerprint(tree: &Path) -> String {
    let Some(root) = tree.parent() else {
        return String::new();
    };
    match crate::guestfs::open_dir(root, tree) {
        Ok(d) => fingerprint_at(&d, tree),
        Err(_) => String::new(),
    }
}

/// `fingerprint` of the open cache directory `tree`: everything relative to descriptors
/// opened `O_NOFOLLOW` (the cache is the guest's, and its processes may be live: a launch
/// adopting a pre-booted session), so a link swapped in anywhere is never listed through.
fn fingerprint_at(tree: &std::os::fd::OwnedFd, shown: &Path) -> String {
    use std::ffi::OsStr;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let names =
        |d: &std::os::fd::OwnedFd| crate::guestfs::list_at_max(d, shown, 4096).unwrap_or_default();
    let sub =
        |d: &std::os::fd::OwnedFd, n: &OsStr| crate::guestfs::open_sub(d, n, shown).ok().flatten();
    // `<bundle id>/com.apple.metal`, and `com.apple.metal` at the top (no bundle id: verify_tree)
    let mut keeps: Vec<(String, std::os::fd::OwnedFd)> = Vec::new();
    for b in names(tree) {
        let b = OsStr::from_bytes(b.to_bytes());
        if b == KEEP {
            continue;
        }
        if let Some(k) = sub(tree, b).and_then(|bd| sub(&bd, OsStr::new(KEEP))) {
            keeps.push((format!("{}/", b.to_string_lossy()), k));
        }
    }
    if let Some(k) = sub(tree, OsStr::new(KEEP)) {
        keeps.push((String::new(), k));
    }
    let mut v = Vec::new();
    for (at, keep) in keeps {
        for ver in names(&keep) {
            let vn = OsStr::from_bytes(ver.to_bytes());
            let Some(vd) = sub(&keep, vn) else { continue };
            for f in [c"libraries.data", c"functions.data"] {
                // SAFETY: a zeroed stat is a valid out buffer; vd is open; f is NUL-terminated.
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                // SAFETY: `vd` is open, `f` NUL-terminated, `st` a local out-buffer
                let r = unsafe {
                    libc::fstatat(
                        vd.as_raw_fd(),
                        f.as_ptr(),
                        &mut st,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                };
                if r == 0 {
                    v.push(format!(
                        "{at}{}/{}:{}:{}.{}",
                        vn.to_string_lossy(),
                        f.to_string_lossy(),
                        st.st_size,
                        st.st_mtime,
                        st.st_mtime_nsec
                    ));
                }
            }
        }
    }
    v.sort();
    v.join("|")
}

unsafe extern "C" {
    // <sys/clonefile.h>
    fn clonefileat(
        src_dirfd: libc::c_int,
        src: *const libc::c_char,
        dst_dirfd: libc::c_int,
        dst: *const libc::c_char,
        flags: u32,
    ) -> libc::c_int;
}
const CLONE_NOFOLLOW: u32 = 0x0001;

fn cname(n: &std::ffi::OsStr) -> Result<std::ffi::CString, String> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(n.as_bytes()).map_err(|_| "NUL in a name".to_string())
}

/// The environment directory holding its Metal cache (`<env>/.vmmate-metal-cache`).
fn cache_root(env_cache: &Path) -> Result<&Path, String> {
    env_cache
        .parent()
        .ok_or_else(|| "Metal cache without a parent".to_string())
}

/// Launch: clones the store's tree for `key` into the environment's (empty) Metal cache
/// `env_cache`. Returns whether it seeded anything.
///
/// The environment is guest-writable: the cache directory is opened (or made) without following
/// a link, the clones are made relative to that directory descriptor, and the seed marker is
/// written atomically without following a link (`guestfs`), so a link planted in a previous run
/// never sends the store's tree, or the marker, anywhere else.
pub fn seed(entry: &Path, env_cache: &Path) -> Result<bool, String> {
    use std::os::fd::AsRawFd;
    let tree = entry.join("tree");
    if !tree.is_dir() {
        return Ok(false);
    }
    let root = cache_root(env_cache)?;
    let dir = crate::guestfs::create_dir_all(root, env_cache).map_err(|e| e.to_string())?;
    // everything below relative to the opened cache directory: a cache swapped for a link
    // afterwards changes nothing
    if crate::guestfs::has_files_at(&dir, env_cache).map_err(|e| e.to_string())? {
        return Ok(false);
    }
    let mut seeded = false;
    for b in std::fs::read_dir(&tree).map_err(|e| format!("{}: {e}", tree.display()))? {
        let b = b.map_err(|e| e.to_string())?;
        let name = b.file_name();
        let n = cname(&name)?;
        let dst = env_cache.join(&name);
        // Empty directories Metal's dirhelper made are replaced by the clone; a link or a file
        // there is removed (the link itself).
        match crate::guestfs::open_sub(&dir, &name, &dst).map_err(|e| e.to_string())? {
            Some(sub) => {
                if crate::guestfs::has_files_at(&sub, &dst).map_err(|e| e.to_string())? {
                    return Err(format!("{} is not empty", dst.display()));
                }
                drop(sub);
                crate::guestfs::remove_tree_at(&dir, &name, &dst).map_err(|e| e.to_string())?;
            }
            None => crate::guestfs::unlink_in(&dir, &name.to_string_lossy(), &dst)
                .map_err(|e| e.to_string())?,
        }
        let src = cname(b.path().as_os_str())?;
        // SAFETY: src is the store's own path, n a name in the open cache directory.
        if unsafe {
            clonefileat(
                libc::AT_FDCWD,
                src.as_ptr(),
                dir.as_raw_fd(),
                n.as_ptr(),
                CLONE_NOFOLLOW,
            )
        } != 0
        {
            return Err(format!(
                "clone into {}: {}",
                dst.display(),
                std::io::Error::last_os_error()
            ));
        }
        seeded = true;
    }
    if seeded {
        // What the environment started from: promoting the unchanged clone is a no-op.
        let _ = crate::guestfs::write_atomic(
            root,
            &env_cache.join(".vmmate-seed"),
            fingerprint_at(&dir, env_cache).as_bytes(),
            0o644,
        );
    }
    Ok(seeded)
}

/// Stop/destroy: promotes the environment's Metal cache `env_cache` into the store entry
/// `entry` (see the module docs). `Ok(None)`: nothing new to promote.
pub fn promote(entry: &Path, env_cache: &Path) -> Result<Option<Stats>, String> {
    use std::os::fd::AsRawFd;
    // The cache is the guest's: a link in its place (to a host Metal cache, say) is never
    // followed; the bundles are cloned relative to the opened directory.
    let root = cache_root(env_cache)?;
    let Ok(cache_dir) = crate::guestfs::open_dir(root, env_cache) else {
        return Ok(None);
    };
    let now = fingerprint_at(&cache_dir, env_cache);
    if now.is_empty() {
        return Ok(None);
    }
    let seed =
        crate::guestfs::read_to_string_capped(root, &env_cache.join(".vmmate-seed"), 1 << 20)
            .unwrap_or_default();
    let stored = std::fs::read_to_string(entry.join("source")).unwrap_or_default();
    if now == seed || now == stored {
        return Ok(None);
    }
    let parent = entry.parent().ok_or("store entry without a parent")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let staging = parent.join(format!(".staging-{}-{nonce}", std::process::id()));
    let result = (|| {
        std::fs::create_dir(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
        let tree = staging.join("tree");
        std::fs::create_dir(&tree).map_err(|e| format!("{}: {e}", tree.display()))?;
        for b in std::fs::read_dir(env_cache).map_err(|e| e.to_string())? {
            let b = b.map_err(|e| e.to_string())?;
            let name = b.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue; // our own markers
            }
            let m = std::fs::symlink_metadata(b.path()).map_err(|e| e.to_string())?;
            if !m.is_dir() {
                return Err(format!("unexpected {:?} in the cache", name));
            }
            let (n, d) = (cname(&name)?, cname(tree.join(&name).as_os_str())?);
            // SAFETY: n is a name in the open cache directory, d our own staging path.
            if unsafe {
                clonefileat(
                    cache_dir.as_raw_fd(),
                    n.as_ptr(),
                    libc::AT_FDCWD,
                    d.as_ptr(),
                    CLONE_NOFOLLOW,
                )
            } != 0
            {
                return Err(format!(
                    "clone {:?}: {}",
                    name,
                    std::io::Error::last_os_error()
                ));
            }
        }
        let st = verify_tree(&tree)?;
        std::fs::write(staging.join("source"), now.as_bytes()).map_err(|e| e.to_string())?;
        std::fs::write(
            staging.join("manifest.json"),
            serde_json::to_vec_pretty(&st).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        // Swap: the old entry moves aside first (a directory cannot be renamed over a
        // non-empty one), then goes.
        let old = parent.join(format!(".old-{}-{nonce}", std::process::id()));
        let had = entry.exists();
        if had {
            std::fs::rename(entry, &old).map_err(|e| format!("{}: {e}", entry.display()))?;
        }
        std::fs::rename(&staging, entry).map_err(|e| format!("{}: {e}", entry.display()))?;
        if had {
            let _ = std::fs::remove_dir_all(&old);
        }
        Ok(st)
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result.map(Some)
}

// --- pipeline manifests ----------------------------------------------
//
// The executor records which pipelines an app built (identifiers and bound-state keys only,
// `vmmate_gpucmd::manifest`) into `<env>/.vmmate-pipelines/<pid>-<n>.vpm`; at stop they are
// merged into the app's manifest in the store (`<home>/cache/shaders/<app>/pipelines.vpm`:
// per app only, since it names shaders, not GPU binaries, and so carries over to another
// engine or GPU); at the next launch the store's manifest goes back as `seed.vpm`, which the
// executor prewarms from. The environment directory is the guest's: everything read from it
// is parsed and bounded (`Manifest::parse`), only re-encoded manifests are written, and every
// file there is opened relative to a directory opened without following links, itself
// without following links, so a link planted by the guest is never followed.

/// The manifest directory, inside the environment (`VMMATE_PIPELINES` for the app).
pub const PIPELINES_DIR: &str = ".vmmate-pipelines";
/// The app's merged manifest, in the store entry's app directory.
pub const MANIFEST_FILE: &str = "pipelines.vpm";
/// Per-process manifests read at one stop.
const MAX_MANIFEST_FILES: usize = 64;
/// Other apps' manifests merged for a seed when the app has none, newest first, and how many
/// entries of the scope directory are looked at to find them.
const MAX_SIBLING_MANIFESTS: usize = 8;
const MAX_SIBLING_SCAN: usize = 512;

impl Key {
    /// The app's pipeline manifest in the store: `<scope dir>/<app>/pipelines.vpm`.
    pub fn manifest_path(&self, home: &Path) -> PathBuf {
        let app: String = self.app.chars().take(32).collect();
        self.scope.dir(home).join(app).join(MANIFEST_FILE)
    }
}

/// What a manifest merge found.
#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
pub struct ManifestStats {
    pub files: usize,
    pub refused: usize,
    pub pipelines: usize,
    pub computes: usize,
    /// What this run's processes recorded (the shader replay's covered set grows by it).
    #[serde(skip)]
    pub recorded: vmmate_gpucmd::manifest::Manifest,
}

fn cpath(p: &Path) -> Result<std::ffi::CString, String> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| format!("{}: NUL", p.display()))
}

/// Opens (making it if `create`) `<env>/.vmmate-pipelines` as a directory, refusing a link.
pub(crate) fn open_pipelines_dir(
    env: &Path,
    create: bool,
) -> Result<Option<std::os::fd::OwnedFd>, String> {
    use std::os::fd::FromRawFd;
    let d = crate::policy::real_path(env).join(PIPELINES_DIR);
    if create {
        match std::fs::symlink_metadata(&d) {
            // a link (or file) planted there is removed as itself, never followed
            Ok(m) if !m.is_dir() => {
                std::fs::remove_file(&d).map_err(|e| format!("{}: {e}", d.display()))?
            }
            _ => {}
        }
        match std::fs::create_dir(&d) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("{}: {e}", d.display())),
        }
    }
    let c = cpath(&d)?;
    // SAFETY: a NUL-terminated path; the returned descriptor is owned below.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if !create && e.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(format!("{}: {e}", d.display()));
    }
    // SAFETY: a descriptor we just opened and own.
    Ok(Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }))
}

pub(crate) fn openat(
    dir: &std::os::fd::OwnedFd,
    name: &str,
    flags: i32,
) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let c = std::ffi::CString::new(name).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    // SAFETY: a live directory descriptor and a NUL-terminated name (no slashes: callers
    // pass fixed or validated names); the descriptor is owned by the File.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: as above.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

pub(crate) fn unlinkat(dir: &std::os::fd::OwnedFd, name: &str) {
    use std::os::fd::AsRawFd;
    if let Ok(c) = std::ffi::CString::new(name) {
        // SAFETY: a live directory descriptor and a NUL-terminated name; unlinkat removes
        // the entry itself (a link is removed, not followed).
        unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), 0) };
    }
}

/// A per-process manifest's name: `<pid>-<n>.vpm`.
fn is_process_manifest(n: &str) -> bool {
    n.strip_suffix(".vpm")
        .and_then(|b| b.split_once('-'))
        .is_some_and(|(a, b)| {
            !a.is_empty()
                && !b.is_empty()
                && a.len() <= 10
                && b.len() <= 20
                && a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit())
        })
}

/// Reads a manifest file (bounded) and parses it.
fn read_manifest(mut f: std::fs::File) -> Result<vmmate_gpucmd::manifest::Manifest, String> {
    use std::io::Read;
    use vmmate_gpucmd::manifest::{MAX_BYTES, Manifest};
    let m = f.metadata().map_err(|e| e.to_string())?;
    if !m.is_file() || m.len() > MAX_BYTES as u64 {
        return Err("not a regular file of manifest size".into());
    }
    let mut b = Vec::with_capacity(m.len() as usize);
    (&mut f)
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut b)
        .map_err(|e| e.to_string())?;
    Manifest::parse(&b).map_err(|e| e.to_string())
}

/// Writes `bytes` to `<dir>/<name>` through a fresh temporary file renamed over it.
pub(crate) fn write_at(dir: &std::os::fd::OwnedFd, name: &str, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    let tmp = format!(".{name}.{}.tmp", std::process::id());
    unlinkat(dir, &tmp);
    let mut f = openat(dir, &tmp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
        .map_err(|e| format!("{tmp}: {e}"))?;
    if let Err(e) = f.write_all(bytes) {
        unlinkat(dir, &tmp);
        return Err(format!("{tmp}: {e}"));
    }
    drop(f);
    let (a, b) = (
        std::ffi::CString::new(tmp.as_str()).map_err(|e| e.to_string())?,
        std::ffi::CString::new(name).map_err(|e| e.to_string())?,
    );
    // SAFETY: both names live in the same directory descriptor; renameat replaces the
    // target entry itself (a link there is replaced, not followed).
    let r = unsafe { libc::renameat(dir.as_raw_fd(), a.as_ptr(), dir.as_raw_fd(), b.as_ptr()) };
    if r != 0 {
        let e = std::io::Error::last_os_error();
        unlinkat(dir, &tmp);
        return Err(format!("{name}: {e}"));
    }
    Ok(())
}

/// The store's manifest at `path` (empty when absent or unreadable).
fn store_manifest(path: &Path) -> vmmate_gpucmd::manifest::Manifest {
    std::fs::File::open(path)
        .ok()
        .and_then(|f| read_manifest(f).ok())
        .unwrap_or_default()
}

/// `VMMATE_SHADER_SEED_SIBLINGS` in the controller's environment: "1" on, anything else off
/// (zero-stutter.md block 3; off until the A/B).
fn seed_siblings_on(v: Option<&str>) -> bool {
    v == Some("1")
}

/// A patched game has a new exe hash and so no manifest of its own, though most of its shaders
/// and states did not change. On such a miss: the newest other manifests of the same scope
/// directory, merged. The scope is why this is safe (module doc "Scope"): by default it is
/// this environment, so nothing crosses to another one; and a manifest cannot introduce a
/// shader, so an entry naming bytes the app does not create stays inert. The cost of a wrong
/// sibling (a launcher, another game in the environment) is parsing it at this launch; the
/// merge at the next stop then keeps only what this app really recorded.
fn sibling_manifests(store_file: &Path) -> vmmate_gpucmd::manifest::Manifest {
    let mut out = vmmate_gpucmd::manifest::Manifest::default();
    let Some(own_app) = store_file.parent() else {
        return out;
    };
    let Some(scope) = own_app.parent() else {
        return out;
    };
    let Ok(dir) = std::fs::read_dir(scope) else {
        return out;
    };
    let Some(scope_fd) = open_dir_nofollow(scope) else {
        return out;
    };
    let mut found: Vec<(std::time::SystemTime, std::ffi::OsString)> = Vec::new();
    for e in dir.flatten().take(MAX_SIBLING_SCAN) {
        if e.path() == own_app {
            continue;
        }
        // (the descriptor goes at once: a scope may hold more apps than the process has them)
        let t = open_sibling(&scope_fd, &e.file_name()).and_then(|f| f.metadata().ok());
        if let Some(meta) = t.filter(std::fs::Metadata::is_file)
            && let Ok(t) = meta.modified()
        {
            found.push((t, e.file_name()));
        }
    }
    found.sort_by_key(|a| std::cmp::Reverse(a.0));
    found.truncate(MAX_SIBLING_MANIFESTS);
    // oldest first, so a full manifest drops the oldest entries (`merged_over`)
    for (_, app) in found.iter().rev() {
        if let Some(m) = open_sibling(&scope_fd, app).and_then(|f| read_manifest(f).ok()) {
            out = out.merged_over(&m);
        }
    }
    out
}

/// A directory, refusing a link as its last component.
fn open_dir_nofollow(d: &Path) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let c = cpath(d).ok()?;
    // SAFETY: a NUL-terminated path; the returned descriptor is owned below.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    // SAFETY: a descriptor we just opened and own.
    (fd >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// An app's manifest in a scope directory, with no link followed at either level, so a swap
/// after any earlier check changes nothing: the store is the controller's, but nothing here
/// trusts that. `O_NONBLOCK`: a planted FIFO must fail the regular-file check, not hang the open.
fn open_sibling(scope: &std::os::fd::OwnedFd, app: &std::ffi::OsStr) -> Option<std::fs::File> {
    let app = app.to_str()?;
    let dir = openat(scope, app, libc::O_RDONLY | libc::O_DIRECTORY).ok()?;
    let dir = std::os::fd::OwnedFd::from(dir);
    openat(&dir, MANIFEST_FILE, libc::O_RDONLY | libc::O_NONBLOCK).ok()
}

/// Launch: empties the environment's manifest directory (what is there came from an
/// earlier run nobody merged, or from another app) and puts the store's manifest for the
/// app there as `seed.vpm`. Returns the directory for `VMMATE_PIPELINES` and how many
/// entries were seeded.
pub fn seed_pipelines(store_file: &Path, env: &Path) -> Result<(PathBuf, usize), String> {
    let dir = open_pipelines_dir(env, true)?.ok_or("no manifest directory")?;
    let shown = crate::policy::real_path(env).join(PIPELINES_DIR);
    for n in names_at(&dir, &shown)? {
        unlinkat(&dir, &n);
    }
    let mut m = store_manifest(store_file);
    if m.is_empty()
        && seed_siblings_on(std::env::var("VMMATE_SHADER_SEED_SIBLINGS").ok().as_deref())
    {
        m = sibling_manifests(store_file);
    }
    let n = m.pipelines.len() + m.computes.len();
    if n > 0 {
        write_at(&dir, "seed.vpm", &m.encode())?;
    }
    Ok((crate::policy::real_path(env).join(PIPELINES_DIR), n))
}

/// Stop: merges the environment's per-process manifests into the store's manifest for the
/// app (`Ok(None)`: nothing recorded). Files that do not parse are refused and counted;
/// every per-process file read is removed.
pub fn collect_pipelines(store_file: &Path, env: &Path) -> Result<Option<ManifestStats>, String> {
    let Some(dir) = open_pipelines_dir(env, false)? else {
        return Ok(None);
    };
    let mut names: Vec<String> =
        names_at(&dir, &crate::policy::real_path(env).join(PIPELINES_DIR))?
            .into_iter()
            .filter(|n| is_process_manifest(n))
            .collect();
    if names.is_empty() {
        return Ok(None);
    }
    names.sort();
    let mut st = ManifestStats::default();
    let mut recorded = vmmate_gpucmd::manifest::Manifest::default();
    for n in &names {
        if st.files + st.refused >= MAX_MANIFEST_FILES {
            break;
        }
        match openat(&dir, n, libc::O_RDONLY | libc::O_NONBLOCK)
            .map_err(|e| e.to_string())
            .and_then(read_manifest)
        {
            Ok(m) => {
                recorded.merge(&m);
                st.files += 1;
            }
            Err(_) => st.refused += 1,
        }
    }
    for n in &names {
        unlinkat(&dir, n);
    }
    if st.files == 0 {
        return Ok(Some(st));
    }
    let parent = store_file.parent().ok_or("store file without a parent")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    // One merge per app at a time (two environments of the app may stop together): an
    // exclusive flock on a lock file next to the manifest, released when it closes.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join(".pipelines.lock"))
        .map_err(|e| format!("{}: {e}", parent.display()))?;
    {
        use std::os::fd::AsRawFd;
        // SAFETY: flock on a descriptor we own; it is released when `lock` closes.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!("lock: {}", std::io::Error::last_os_error()));
        }
    }
    // The latest run's entries first: a full manifest drops its oldest entries.
    let merged = store_manifest(store_file).merged_over(&recorded);
    st.pipelines = merged.pipelines.len();
    st.computes = merged.computes.len();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = parent.join(format!(
        ".{MANIFEST_FILE}.{}-{nonce}.tmp",
        std::process::id()
    ));
    std::fs::write(&tmp, merged.encode()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, store_file) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", store_file.display()));
    }
    drop(lock);
    st.recorded = recorded;
    Ok(Some(st))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A container with `bodies` (keys = their index repeated), in Metal's layout.
    fn container(magic: u32, bodies: &[Vec<u8>]) -> (Vec<u8>, Vec<u8>) {
        let mut list = vec![0xabu8; 32];
        list.extend(magic.to_le_bytes());
        list.extend((bodies.len() as u32).to_le_bytes());
        list.extend(0u32.to_le_bytes());
        let mut data = Vec::new();
        for (i, b) in bodies.iter().enumerate() {
            let off = data.len().next_multiple_of(64);
            data.resize(off, 0);
            let key = [i as u8 + 1; 32];
            data.extend(crate::util::sha256(b));
            data.extend(key);
            data.extend(b);
            list.extend(((64 + b.len()) as u64).to_le_bytes());
            list.extend((off as u64).to_le_bytes());
            list.extend(key);
            list.extend(0u64.to_le_bytes());
        }
        data.resize(data.len() + 4096, 0); // Metal leaves slack at the end
        (list, data)
    }

    fn metallib(n: usize) -> Vec<u8> {
        let mut b = vec![7u8; n];
        b[..4].copy_from_slice(b"MTLB");
        b[16..24].copy_from_slice(&(n as u64).to_le_bytes());
        b
    }

    /// A real environment's Metal cache (`VMM_SHC_TREE=<env>/.vmmate-metal-cache`, a
    /// copy is verified): `cargo test -p vmmate shadercache -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn verifies_a_real_metal_cache() {
        let Some(src) = std::env::var_os("VMM_SHC_TREE") else {
            return;
        };
        let d = tmp("real");
        let tree = d.join("tree");
        std::fs::create_dir(&tree).unwrap();
        for b in std::fs::read_dir(&src).unwrap().flatten() {
            if !b.file_name().to_string_lossy().starts_with('.') {
                crate::env::clone_tree(&b.path(), &tree.join(b.file_name())).unwrap();
            }
        }
        println!("{:?}", verify_tree(&tree));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn containers_verify_every_entry() {
        let (l, d) = container(0x4bee_e0e1, &[metallib(100), metallib(300)]);
        assert_eq!(verify_container(&l, &d, true), Ok(2));
        let (fl, fd) = container(0x5523_3218, &[vec![0xcf, 0xfa, 0xed, 0xfe, 1, 2]]);
        assert_eq!(verify_container(&fl, &fd, false), Ok(1));
        assert!(verify_container(&fl, &fd, true).is_err(), "not metallibs");
        // A flipped body byte, a wrong key, a record past the end, a truncated list.
        let mut bad = d.clone();
        bad[64 + 50] ^= 1;
        assert!(
            verify_container(&l, &bad, true)
                .unwrap_err()
                .contains("digest")
        );
        let mut bad = d.clone();
        bad[40] ^= 1;
        assert!(
            verify_container(&l, &bad, true)
                .unwrap_err()
                .contains("key")
        );
        assert!(verify_container(&l, &d[..200], true).is_err());
        assert!(verify_container(&l[..l.len() - 1], &d, true).is_err());
        // A library body that is not a whole metallib.
        let mut short = metallib(100);
        short[16] = 99;
        let (l2, d2) = container(1, &[short]);
        assert!(
            verify_container(&l2, &d2, true)
                .unwrap_err()
                .contains("metallib")
        );
    }

    /// One list entry of a test container.
    enum Op {
        /// A record of `body` under key `[k; 32]`, appended to the data file.
        Rec(Vec<u8>, u8),
        /// A record of `body` under key `[k; 32]` written over the data of record `ordinal`
        /// (which a removal has freed: macOS 27.2 reuses that space).
        RecOver(Vec<u8>, u8, usize),
        /// The removal of record `ordinal` (removals not counted), under key `[k; 32]`.
        Remove(u64, u8),
    }

    /// A container of `ops` in Metal's macOS 27.2 layout (records, removals, reused space).
    fn container_ops(magic: u32, ops: &[Op]) -> (Vec<u8>, Vec<u8>) {
        let mut list = vec![0xabu8; 32];
        list.extend(magic.to_le_bytes());
        list.extend(0u32.to_le_bytes()); // the count lags, as seen on 27.2
        list.extend(0u32.to_le_bytes());
        let mut data = Vec::new();
        let mut offs = Vec::new();
        for op in ops {
            match op {
                Op::Rec(b, k) | Op::RecOver(b, k, _) => {
                    let off = match op {
                        Op::RecOver(_, _, o) => offs[*o],
                        _ => data.len().next_multiple_of(64),
                    };
                    let end = off + 64 + b.len();
                    if data.len() < end {
                        data.resize(end, 0);
                    }
                    data[off..off + 32].copy_from_slice(&crate::util::sha256(b));
                    data[off + 32..off + 64].copy_from_slice(&[*k; 32]);
                    data[off + 64..end].copy_from_slice(b);
                    offs.push(off);
                    list.extend(((64 + b.len()) as u64).to_le_bytes());
                    list.extend((off as u64).to_le_bytes());
                    list.extend([*k; 32]);
                    list.extend(KIND_RECORD.to_le_bytes());
                }
                Op::Remove(ord, k) => {
                    list.extend(0u64.to_le_bytes());
                    list.extend(ord.to_le_bytes());
                    list.extend([*k; 32]);
                    list.extend(KIND_REMOVAL.to_le_bytes());
                }
            }
        }
        data.resize(data.len() + 4096, 0);
        (list, data)
    }

    /// An independent reading of a container (the test's model): every removal names an
    /// earlier record not yet removed, under the same key; every record not removed lies
    /// inside the data file with its key and digest, and no two of them overlap.
    fn model_accepts(list: &[u8], data: &[u8], libraries: bool) -> bool {
        if list.len() < LIST_HEADER || !(list.len() - LIST_HEADER).is_multiple_of(LIST_ENTRY) {
            return false;
        }
        let counted = u32::from_le_bytes(list[36..40].try_into().unwrap()) as usize;
        let n = (list.len() - LIST_HEADER) / LIST_ENTRY;
        if counted > n {
            return false;
        }
        // (length, offset, key, removed)
        let mut recs: Vec<(u64, u64, [u8; 32], bool)> = Vec::new();
        for i in 0..n {
            let e = &list[LIST_HEADER + i * LIST_ENTRY..][..LIST_ENTRY];
            let len = u64::from_le_bytes(e[..8].try_into().unwrap());
            let off = u64::from_le_bytes(e[8..16].try_into().unwrap());
            let key: [u8; 32] = e[16..48].try_into().unwrap();
            match u64::from_le_bytes(e[48..56].try_into().unwrap()) {
                0 => recs.push((len, off, key, false)),
                1 => {
                    let Some(r) = usize::try_from(off).ok().and_then(|o| recs.get_mut(o)) else {
                        return false;
                    };
                    if len != 0 || r.3 || r.2 != key {
                        return false;
                    }
                    r.3 = true;
                }
                _ => return false,
            }
        }
        let mut used: Vec<(u128, u128)> = Vec::new();
        for &(len, off, key, removed) in &recs {
            let (s, e) = (off as u128, off as u128 + len as u128);
            if len < 64 || e > data.len() as u128 {
                return false;
            }
            if removed {
                continue;
            }
            if used.iter().any(|&(a, b)| s < b && a < e) {
                return false;
            }
            used.push((s, e));
            let r = &data[s as usize..e as usize];
            if r[32..64] != key || crate::util::sha256(&r[64..]).as_slice() != &r[..32] {
                return false;
            }
            let b = &r[64..];
            let metallib = b.len() >= 24
                && &b[..4] == b"MTLB"
                && u64::from_le_bytes(b[16..24].try_into().unwrap()) == b.len() as u64;
            if libraries && !metallib && !model_v1(b) {
                return false;
            }
        }
        true
    }

    /// A version 1 library record in the layout macOS 27.2 writes: `u64 1`, 12 (offset,
    /// length) pairs, sections back to back (log, reflection, names, empty, code, absent,
    /// "default.metallib", 12 + 4 + 4 + 4 bytes), the code a bitcode wrapper of `bitcode`
    /// bytes followed by `pad` bytes.
    fn lib_v1(bitcode: usize, pad: usize, log: bool) -> Vec<u8> {
        let mut code = Vec::new();
        let mut w = Vec::new();
        w.extend(0x0B17_C0DEu32.to_le_bytes());
        w.extend(0u32.to_le_bytes());
        w.extend(20u32.to_le_bytes());
        w.extend((bitcode as u32).to_le_bytes());
        w.extend((-1i32).to_le_bytes());
        let mut bc = b"BC\xC0\xDE".to_vec();
        bc.resize(bitcode.max(4), 0x35);
        w.extend(&bc[..bitcode.max(4)]);
        w.resize(w.len() + pad, 0);
        code.extend((w.len() as u32).to_le_bytes());
        code.extend(w);
        let log = if log {
            b"program_source:1:1: warning\n\0".to_vec()
        } else {
            Vec::new()
        };
        let sections: [Vec<u8>; 12] = [
            log,
            vec![9; 48],
            b"\0vs_main\0in0_position0\0".to_vec(),
            Vec::new(),
            code,
            Vec::new(),
            b"default.metallib\0".to_vec(),
            vec![1; 12],
            vec![0; 4],
            vec![0; 4],
            vec![0; 4],
            Vec::new(),
        ];
        let mut b = 1u64.to_le_bytes().to_vec();
        let mut body: Vec<u8> = Vec::new();
        let mut at = LIB_V1_HEADER;
        for (i, s) in sections.iter().enumerate() {
            // an empty section keeps its offset (seen: section 3), an absent one is (0, 0)
            let (off, len) = if s.is_empty() && i != 3 {
                (0, 0)
            } else {
                (at, s.len())
            };
            b.extend((off as u32).to_le_bytes());
            b.extend((len as u32).to_le_bytes());
            body.extend(s);
            at += s.len();
        }
        b.extend(body);
        b
    }

    /// The test's reading of a version 1 library record (see `library_record_v1`).
    fn model_v1(b: &[u8]) -> bool {
        let rd = |o: usize| -> Option<usize> {
            Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?) as usize)
        };
        if b.len() < 104 || b[..8] != 1u64.to_le_bytes() {
            return false;
        }
        let mut end = 104;
        let mut code = None;
        for s in 0..12 {
            let (o, n) = (rd(8 + 8 * s).unwrap(), rd(12 + 8 * s).unwrap());
            if o == 0 && n == 0 {
                continue;
            }
            if o != end || o + n > b.len() {
                return false;
            }
            end = o + n;
            if s == 4 {
                code = Some(&b[o..end]);
            }
        }
        let Some(c) = code else { return false };
        if end != b.len() || c.len() < 4 {
            return false;
        }
        let r = |o: usize| -> Option<usize> {
            Some(u32::from_le_bytes(c.get(o..o + 4)?.try_into().ok()?) as usize)
        };
        let (Some(n), Some(m), Some(v), Some(bo), Some(bs)) = (r(0), r(4), r(8), r(12), r(16))
        else {
            return false;
        };
        n == c.len() - 4
            && m == 0x0B17_C0DE
            && v == 0
            && bo >= 20
            && bs >= 4
            && bo + bs <= n
            && c.get(4 + bo..4 + bo + 4) == Some(b"BC\xC0\xDE".as_slice())
    }

    #[test]
    fn version_1_library_records_verify() {
        for (bitcode, pad, log) in [(4, 0, true), (3600, 8, true), (100, 12, false)] {
            let b = lib_v1(bitcode, pad, log);
            assert_eq!(library_record_v1(&b), Ok(()), "{bitcode} {pad} {log}");
            assert!(model_v1(&b));
            let (l, d) = container(0x2ff4_80c9, &[b, metallib(100)]);
            assert_eq!(
                verify_container(&l, &d, true),
                Ok(2),
                "mixed with a metallib"
            );
        }
        let good = lib_v1(200, 4, true);
        let refused = |b: &[u8], what: &str| {
            let e = library_record_v1(b).unwrap_err();
            assert!(e.contains(what), "{e} (want {what})");
            assert!(!model_v1(b));
        };
        let mut b = good.clone();
        b[0] = 2;
        refused(&b, "version");
        refused(&good[..good.len() - 1], "past the end");
        let mut b = good.clone();
        b.push(0);
        refused(&b, "after the last section");
        refused(&good[..60], "shorter than its header");
        // a section overlapping the header, one overlapping the previous, a gap
        for (field, v) in [(8usize, 0x60u32), (8 + 8 * 2, 0x70), (8 + 8 * 6 + 4, 1)] {
            let mut b = good.clone();
            b[field..field + 4].copy_from_slice(&v.to_le_bytes());
            assert!(
                library_record_v1(&b).is_err() && !model_v1(&b),
                "field {field}"
            );
        }
        // the code section absent, its size wrong, not a wrapper, bitcode outside it
        let code = |b: &[u8]| u32::from_le_bytes(b[8 + 32..8 + 36].try_into().unwrap()) as usize;
        let c = code(&good);
        let mut b = good.clone();
        b[c] ^= 1;
        refused(&b, "code size");
        let mut b = good.clone();
        b[c + 4] ^= 1;
        refused(&b, "bitcode wrapper");
        let mut b = good.clone();
        b[c + 4 + 12..c + 4 + 16].copy_from_slice(&u32::MAX.to_le_bytes());
        refused(&b, "outside");
        let mut b = good.clone();
        b[c + 4 + 8..c + 4 + 12].copy_from_slice(&4u32.to_le_bytes());
        refused(&b, "outside");
        let mut b = good.clone();
        b[c + 4 + 20] ^= 1;
        refused(&b, "not bitcode");
    }

    /// Fuzz: every truncation and every single-byte change (each bit, and 0x00/0xff) of
    /// version 1 records verifies only where the model agrees, and never panics.
    #[test]
    fn fuzzed_version_1_records_match_the_model() {
        let mut refused = 0usize;
        for (bitcode, pad, log) in [(40, 0, true), (64, 12, false)] {
            let good = lib_v1(bitcode, pad, log);
            for cut in 0..good.len() {
                assert!(library_record_v1(&good[..cut]).is_err() && !model_v1(&good[..cut]));
            }
            for at in 0..good.len() {
                for v in (0..8).map(|k| good[at] ^ (1 << k)).chain([0, 0xff]) {
                    let mut b = good.clone();
                    b[at] = v;
                    let ok = library_record_v1(&b).is_ok();
                    assert_eq!(ok, model_v1(&b), "byte {at} = {v:#x}");
                    refused += !ok as usize;
                }
            }
            // whole fields set to extreme values: every (offset, length) of the header, and
            // the code section's size and its wrapper's offset and size
            let code = u32::from_le_bytes(good[40..44].try_into().unwrap()) as usize;
            let fields = (0..2 * LIB_V1_SECTIONS).map(|f| 8 + 4 * f).chain([
                code,
                code + 4 + 8,
                code + 4 + 12,
            ]);
            let n = good.len() as u32;
            for at in fields {
                for v in [0, 1, 4, 20, 104, n - 1, n, n + 1, u32::MAX / 2, u32::MAX] {
                    let mut b = good.clone();
                    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
                    let ok = library_record_v1(&b).is_ok();
                    assert_eq!(ok, model_v1(&b), "field {at} = {v:#x}");
                    refused += !ok as usize;
                }
            }
        }
        assert!(refused > 500, "{refused}");
    }

    #[test]
    fn removals_of_replaced_records_verify() {
        // The shape of Heaven's function cache on macOS 27.2 (19 removals in 274 entries):
        // record, removal of it, its replacement under the same key.
        let ops = [
            Op::Rec(vec![1; 40], 1),
            Op::Rec(vec![2; 30], 2),
            Op::Remove(0, 1),
            Op::Rec(vec![3; 50], 1),
            Op::Remove(2, 1), // the replacement (ordinal 2: removals not counted)
            Op::Rec(vec![4; 50], 1),
        ];
        let (l, d) = container_ops(7, &ops);
        assert_eq!(verify_container(&l, &d, false), Ok(2), "records in place");
        assert!(model_accepts(&l, &d, false));
        // A removed record's space reused by a later record (seen on 27.2: the removed
        // record no longer verifies, which does not matter), the list order kept.
        let ops = [
            Op::Rec(vec![1; 200], 1),
            Op::Rec(vec![2; 30], 2),
            Op::Remove(0, 1),
            Op::RecOver(vec![3; 50], 3, 0),
            Op::Rec(vec![4; 50], 1),
        ];
        let (l, d) = container_ops(7, &ops);
        assert_eq!(verify_container(&l, &d, false), Ok(3));
        assert!(model_accepts(&l, &d, false));
        // ... but not the space of a record still in place
        let (l, d) = container_ops(
            7,
            &[Op::Rec(vec![1; 200], 1), Op::RecOver(vec![3; 50], 3, 0)],
        );
        assert!(
            verify_container(&l, &d, false)
                .unwrap_err()
                .contains("entry 0: record key differs")
        );
        assert!(!model_accepts(&l, &d, false));
        // two records in place over the same bytes (each verifies alone)
        let (mut l, d) = container_ops(7, &[Op::Rec(vec![1; 200], 1)]);
        l.extend_from_within(LIST_HEADER..LIST_HEADER + LIST_ENTRY);
        assert!(
            verify_container(&l, &d, false)
                .unwrap_err()
                .contains("overlaps entry 0")
        );
        assert!(!model_accepts(&l, &d, false));
        // a removed record's bytes are not checked, but its span must lie in the data file
        let (l, mut d) = container_ops(7, &[Op::Rec(vec![1; 20], 1), Op::Remove(0, 1)]);
        d[..84].fill(0xee);
        assert_eq!(verify_container(&l, &d, false), Ok(0));
        assert!(model_accepts(&l, &d, false));
        for (field, v) in [
            (0, u64::MAX),
            (8, u64::MAX),
            (8, d.len() as u64 - 10),
            (0, 10),
        ] {
            let mut l = l.clone();
            l[LIST_HEADER + field..LIST_HEADER + field + 8].copy_from_slice(&v.to_le_bytes());
            assert!(
                verify_container(&l, &d, false).is_err(),
                "field {field} = {v:#x}"
            );
            assert!(!model_accepts(&l, &d, false));
        }
        let refused = |ops: &[Op], what: &str| {
            let (l, d) = container_ops(7, ops);
            let e = verify_container(&l, &d, false).unwrap_err();
            assert!(e.contains(what), "{e}");
            assert!(!model_accepts(&l, &d, false));
        };
        let r = || Op::Rec(vec![9; 20], 1);
        refused(&[Op::Remove(0, 1)], "not before it");
        refused(&[r(), Op::Remove(1, 1)], "not before it");
        refused(&[r(), Op::Remove(u64::MAX, 1)], "not before it");
        refused(&[r(), Op::Remove(0, 2)], "under its key");
        refused(&[r(), Op::Remove(0, 1), Op::Remove(0, 1)], "not in place");
        // a removal with a length, an unknown kind
        let (mut l, d) = container_ops(7, &[r(), Op::Remove(0, 1)]);
        l[LIST_HEADER + LIST_ENTRY] = 64;
        assert!(
            verify_container(&l, &d, false)
                .unwrap_err()
                .contains("with a length")
        );
        let (mut l, d) = container_ops(7, &[r()]);
        l[LIST_HEADER + 48] = 2;
        assert!(
            verify_container(&l, &d, false)
                .unwrap_err()
                .contains("unknown kind")
        );
        l[LIST_HEADER + 48] = 0;
        l[LIST_HEADER + 55] = 0x80;
        assert!(
            verify_container(&l, &d, false)
                .unwrap_err()
                .contains("unknown kind")
        );
    }

    /// xorshift64*: the fuzz tests' deterministic generator (no seed from the clock).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// A random container: records under a few keys, removals of records still in place,
    /// later records written over removed ones' space; with `bad`, sometimes a wrong removal
    /// (twice, a future ordinal, another key) too. Returns whether it is valid by construction.
    fn random_container(rng: &mut Rng, libraries: bool, bad: bool) -> (Vec<u8>, Vec<u8>, bool) {
        let mut ops = Vec::new();
        let mut live: Vec<(u64, u8)> = Vec::new();
        // removed records whose space no later record took yet: (ordinal, body length)
        let mut free: Vec<(usize, usize)> = Vec::new();
        let mut lens = Vec::new();
        let mut valid = true;
        for _ in 0..1 + rng.below(24) {
            if bad && rng.below(10) == 0 {
                let o = lens.len() as u64;
                ops.push(match rng.below(3) {
                    0 if !free.is_empty() => Op::Remove(free[0].0 as u64, 1),
                    1 => Op::Remove(o + rng.below(3) as u64, 1),
                    _ if !live.is_empty() => Op::Remove(live[0].0, live[0].1 % 6 + 1),
                    _ => Op::Remove(o, 1),
                });
                valid = false;
            } else if !live.is_empty() && rng.below(4) == 0 {
                let (o, k) = live.swap_remove(rng.below(live.len()));
                ops.push(Op::Remove(o, k));
                free.push((o as usize, lens[o as usize]));
            } else {
                let k = 1 + rng.below(6) as u8;
                let body: Vec<u8> = if libraries && rng.below(2) == 0 {
                    metallib(24 + rng.below(200))
                } else if libraries {
                    lib_v1(4 + rng.below(200), rng.below(16), rng.below(2) == 0)
                } else {
                    (0..rng.below(300)).map(|_| rng.next() as u8).collect()
                };
                let over = free.iter().position(|&(_, n)| n >= body.len());
                let o = lens.len() as u64;
                lens.push(body.len());
                ops.push(match over {
                    Some(f) if rng.below(2) == 0 => Op::RecOver(body, k, free.swap_remove(f).0),
                    _ => Op::Rec(body, k),
                });
                live.push((o, k));
            }
        }
        let (l, d) = container_ops(rng.next() as u32, &ops);
        (l, d, valid)
    }

    /// Fuzz: random valid containers verify; every truncation and random corruption (single
    /// bytes, list fields set to extreme values, data bytes) either is refused or is one the
    /// model accepts too, and nothing panics (the verifier reads guest-written files).
    #[test]
    fn fuzzed_containers_never_pass_what_the_model_refuses() {
        let mut rng = Rng(0x5eed_cafe_f00d_0001);
        let mut refused = 0usize;
        for round in 0..300 {
            let libraries = round % 3 == 0;
            let (l, d, valid) = random_container(&mut rng, libraries, round % 4 == 3);
            let ok = verify_container(&l, &d, libraries).is_ok();
            assert_eq!(ok, model_accepts(&l, &d, libraries), "round {round}");
            assert_eq!(ok, valid, "round {round}: valid by construction or not");
            let mut check = |l: &[u8], d: &[u8]| {
                let ok = verify_container(l, d, libraries).is_ok();
                assert_eq!(ok, model_accepts(l, d, libraries), "round {round}");
                refused += !ok as usize;
            };
            for cut in [0, 1, 31, 36, 40, 43, 44, l.len() / 2, l.len() - 1] {
                check(&l[..cut.min(l.len())], &d);
            }
            check(&l, &d[..rng.below(d.len())]);
            for _ in 0..40 {
                let mut m = l.clone();
                let at = rng.below(m.len());
                m[at] ^= 1 << rng.below(8);
                check(&m, &d);
                let mut m = l.clone();
                if m.len() > LIST_HEADER {
                    // a whole field of an entry: length, offset, a key byte or the kind
                    let e =
                        LIST_HEADER + rng.below((m.len() - LIST_HEADER) / LIST_ENTRY) * LIST_ENTRY;
                    let f = [0, 8, 16, 48][rng.below(4)];
                    let v: u64 =
                        [0, 1, 2, 63, 64, u64::MAX, u64::MAX / 2, rng.next()][rng.below(8)];
                    let width = if f == 16 { 1 } else { 8 };
                    m[e + f..e + f + width].copy_from_slice(&v.to_le_bytes()[..width]);
                    check(&m, &d);
                }
                let mut m = d.clone();
                let at = rng.below(m.len());
                m[at] ^= 1 << rng.below(8);
                check(&l, &m);
            }
        }
        assert!(
            refused > 1000,
            "the corruptions were refused {refused} times"
        );
    }

    pub(crate) fn tree_with(dir: &Path, bundle: &str) {
        let v = dir.join(bundle).join(KEEP).join("32024");
        std::fs::create_dir_all(&v).unwrap();
        let (l, d) = container(2, &[metallib(64)]);
        std::fs::write(v.join("libraries.list"), l).unwrap();
        std::fs::write(v.join("libraries.data"), d).unwrap();
        let g = dir.join(bundle).join(KEEP).join("16777235_402");
        std::fs::create_dir_all(&g).unwrap();
        let (l, d) = container(3, &[vec![1, 2, 3]]);
        std::fs::write(g.join("functions.list"), l).unwrap();
        std::fs::write(g.join("functions.data"), d).unwrap();
        let fe = dir.join(bundle).join("com.apple.metalfe");
        std::fs::create_dir_all(&fe).unwrap();
        std::fs::write(fe.join("modules.timestamp"), b"").unwrap();
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-shc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// launch-adopt: the cache is read next to live engine processes, so `has_files` never
    /// follows a link (a planted one counts as files: no promotion from it).
    #[test]
    fn has_files_reads_the_cache_without_following_links() {
        let d = tmp("hasfiles");
        let cache = d.join(".vmmate-metal-cache");
        assert!(!has_files(&cache), "missing: nothing");
        std::fs::create_dir_all(cache.join("b/com.apple.metal")).unwrap();
        assert!(!has_files(&cache), "empty directories only");
        std::fs::write(cache.join("b/com.apple.metal/x"), b"1").unwrap();
        assert!(has_files(&cache));
        // the cache swapped for a link to an empty host directory: counts as files
        std::fs::remove_dir_all(&cache).unwrap();
        let elsewhere = d.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &cache).unwrap();
        assert!(has_files(&cache), "a link is never listed through");
        // a link inside the cache is not a file and is not followed
        std::fs::remove_file(&cache).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(elsewhere.join("host"), b"1").unwrap();
        std::os::unix::fs::symlink(&elsewhere, cache.join("l")).unwrap();
        assert!(!has_files(&cache));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn trees_with_anything_unexpected_are_refused() {
        let d = tmp("tree");
        tree_with(&d, "com.codeweavers.CrossOver.wineloader");
        let st = verify_tree(&d).unwrap();
        assert_eq!((st.containers, st.entries), (2, 2));
        assert!(
            !d.join("com.codeweavers.CrossOver.wineloader/com.apple.metalfe")
                .exists()
        );
        let v = d
            .join("com.codeweavers.CrossOver.wineloader")
            .join(KEEP)
            .join("32024");
        // A link, an unknown file, a half pair, a bad top-level name.
        std::os::unix::fs::symlink("/etc/hosts", v.join("libraries.extra")).unwrap();
        assert!(verify_tree(&d).is_err());
        std::fs::remove_file(v.join("libraries.extra")).unwrap();
        std::fs::write(v.join("evil.sh"), b"x").unwrap();
        assert!(verify_tree(&d).is_err());
        std::fs::remove_file(v.join("evil.sh")).unwrap();
        std::fs::remove_file(v.join("libraries.data")).unwrap();
        assert!(verify_tree(&d).unwrap_err().contains("half a pair"));
        let _ = std::fs::remove_dir_all(&d);
        let d = tmp("top");
        tree_with(&d, "..x");
        assert!(verify_tree(&d).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The layout of a process without a bundle identifier: the sub-caches at the top.
    fn flat_tree(dir: &Path) {
        let t = tmp("flat-src");
        tree_with(&t, "b");
        for e in std::fs::read_dir(t.join("b")).unwrap().flatten() {
            std::fs::rename(e.path(), dir.join(e.file_name())).unwrap();
        }
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn caches_without_a_bundle_directory_verify() {
        let d = tmp("flat");
        flat_tree(&d);
        let fp = fingerprint(&d);
        assert!(fp.contains("32024/libraries.data:"), "{fp}");
        let st = verify_tree(&d).unwrap();
        assert_eq!((st.containers, st.entries), (2, 2));
        assert!(
            !d.join("com.apple.metalfe").exists(),
            "dropped at the top too"
        );
        // Both layouts in one tree (a store entry from before the loader change, extended after).
        tree_with(&d, "com.codeweavers.CrossOver.wineloader");
        assert_eq!(verify_tree(&d).unwrap().containers, 4);
        assert_eq!(fingerprint(&d).matches('|').count(), 3);
        // Still nothing unexpected: a file named like the kept cache, an odd version, a link.
        std::fs::write(d.join(KEEP).join("32024").join("evil.sh"), b"x").unwrap();
        assert!(
            verify_tree(&d)
                .unwrap_err()
                .contains("unexpected com.apple.metal/32024/evil.sh")
        );
        std::fs::remove_file(d.join(KEEP).join("32024").join("evil.sh")).unwrap();
        std::fs::create_dir(d.join(KEEP).join("x1")).unwrap();
        assert!(verify_tree(&d).is_err());
        std::fs::remove_dir(d.join(KEEP).join("x1")).unwrap();
        // a link to a directory outside (here: a cache-shaped one) is neither verified nor fingerprinted
        let outside = tmp("flat-outside");
        std::fs::rename(d.join(KEEP), outside.join(KEEP)).unwrap();
        std::os::unix::fs::symlink(outside.join(KEEP), d.join(KEEP)).unwrap();
        assert!(verify_tree(&d).is_err(), "a link in place of the cache");
        assert!(
            fingerprint(&d)
                .split('|')
                .all(|e| e.starts_with("com.codeweavers.CrossOver.wineloader/")),
            "nothing read through the link"
        );
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::remove_file(d.join(KEEP)).unwrap();
        std::fs::write(d.join(KEEP), b"x").unwrap();
        assert!(verify_tree(&d).is_err(), "a file in place of the cache");
        let _ = std::fs::remove_dir_all(&d);
        // ...and a promotion of one, seeded back into a fresh environment.
        let root = tmp("flat-store");
        let entry = root.join("store/app/engine/gpu");
        let env1 = root.join("env1");
        std::fs::create_dir_all(&env1).unwrap();
        flat_tree(&env1);
        assert_eq!(
            promote(&entry, &env1).unwrap().expect("promoted").entries,
            2
        );
        assert!(
            entry
                .join("tree/com.apple.metal/32024/libraries.data")
                .is_file()
        );
        let env2 = root.join("env2");
        std::fs::create_dir_all(env2.join(KEEP)).unwrap();
        assert!(seed(&entry, &env2).unwrap());
        assert!(
            env2.join("com.apple.metal/16777235_402/functions.list")
                .is_file()
        );
        assert!(promote(&entry, &env2).unwrap().is_none(), "unchanged clone");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn promote_then_seed_round_trips_and_skips_unchanged() {
        let root = tmp("store");
        let entry = root.join("store/app/engine/gpu");
        let env1 = root.join("env1");
        tree_with(&env1, "com.codeweavers.CrossOver.wineloader");
        let st = promote(&entry, &env1).unwrap().expect("promoted");
        assert_eq!(st.entries, 2);
        assert!(
            entry
                .join(
                    "tree/com.codeweavers.CrossOver.wineloader/com.apple.metal/32024/libraries.data"
                )
                .is_file()
        );
        assert!(
            promote(&entry, &env1).unwrap().is_none(),
            "unchanged: no new promotion"
        );
        // A fresh environment is seeded with a clone; an unchanged clone is not promoted.
        let env2 = root.join("env2");
        std::fs::create_dir_all(env2.join("com.codeweavers.CrossOver.wineloader")).unwrap();
        assert!(seed(&entry, &env2).unwrap());
        assert!(
            env2.join(
                "com.codeweavers.CrossOver.wineloader/com.apple.metal/16777235_402/functions.list"
            )
            .is_file()
        );
        assert!(promote(&entry, &env2).unwrap().is_none());
        assert!(
            !seed(&entry, &env2).unwrap(),
            "only empty caches are seeded"
        );
        // A corrupted cache is refused and leaves the store as it was.
        let lib =
            env2.join("com.codeweavers.CrossOver.wineloader/com.apple.metal/32024/libraries.data");
        let mut b = std::fs::read(&lib).unwrap();
        b[64 + 10] ^= 0xff;
        std::fs::write(&lib, b).unwrap();
        assert!(promote(&entry, &env2).is_err());
        assert!(entry.join("manifest.json").is_file());
        assert!(
            std::fs::read_dir(entry.parent().unwrap())
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with(".staging")),
            "no staging left behind"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn manifest_of(n: u64) -> vmmate_gpucmd::manifest::Manifest {
        use vmmate_gpucmd::manifest::{Manifest, ShaderRef};
        let mut m = Manifest::default();
        for i in 0..n {
            m.computes.insert(ShaderRef { hash: i, len: 10 });
        }
        m
    }

    #[test]
    fn pipeline_manifests_round_trip_through_the_store() {
        let root = tmp("pipes");
        let env = root.join("env");
        std::fs::create_dir_all(&env).unwrap();
        let store = root.join("store/app/pipelines.vpm");
        // nothing recorded: nothing to collect, an empty seed
        assert_eq!(collect_pipelines(&store, &env), Ok(None));
        let (dir, n) = seed_pipelines(&store, &env).unwrap();
        assert_eq!(n, 0);
        assert!(!dir.join("seed.vpm").exists());
        // two processes recorded; a junk file and a bad manifest are refused or ignored
        std::fs::write(dir.join("100-0.vpm"), manifest_of(3).encode()).unwrap();
        std::fs::write(dir.join("101-0.vpm"), manifest_of(5).encode()).unwrap();
        std::fs::write(dir.join("102-0.vpm"), b"VMMPIPE\0garbage").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        let st = collect_pipelines(&store, &env).unwrap().unwrap();
        assert_eq!((st.files, st.refused, st.computes), (2, 1, 5));
        assert!(!dir.join("100-0.vpm").exists());
        // the next launch seeds it (and clears what was left)
        let (dir, n) = seed_pipelines(&store, &env).unwrap();
        assert_eq!(n, 5);
        assert!(!dir.join("notes.txt").exists());
        let seed =
            vmmate_gpucmd::manifest::Manifest::parse(&std::fs::read(dir.join("seed.vpm")).unwrap())
                .unwrap();
        assert_eq!(seed, manifest_of(5));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// fix-ctl (review S2): one environment's promotion never reaches another environment's
    /// seed unless the controller was told the store is shared; stale scopes and the old
    /// unscoped layout are swept.
    #[test]
    fn a_patched_exe_seeds_from_its_scopes_other_manifests_only() {
        use std::os::unix::fs::symlink;
        let home = tmp("sibling-seed");
        let key = |app: &str, env: &str| Key {
            app: app.into(),
            engine: "e".into(),
            gpu: "g".into(),
            scope: Scope::Env(env.into()),
        };
        let path = |app: &str, env: &str| key(app, env).manifest_path(&home);
        let put = |app: &str, env: &str, m: &vmmate_gpucmd::manifest::Manifest| {
            let p = path(app, env);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, m.encode()).unwrap();
        };
        // this environment's old exe, and another environment's: only the first may be used
        put("old", "aaaaaaaaaaaaaaaa", &manifest_of(1));
        put("foreign", "bbbbbbbbbbbbbbbb", &manifest_of(2));
        // a planted link in the store is not followed, for the manifest or its app directory
        let linked = home.join("planted.vpm");
        std::fs::write(&linked, manifest_of(3).encode()).unwrap();
        let link_app = path("linked", "aaaaaaaaaaaaaaaa");
        std::fs::create_dir_all(link_app.parent().unwrap()).unwrap();
        symlink(&linked, &link_app).unwrap();
        let elsewhere = home.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join(MANIFEST_FILE), manifest_of(4).encode()).unwrap();
        let dir_link = path("dirlink", "aaaaaaaaaaaaaaaa");
        std::fs::create_dir_all(dir_link.parent().unwrap().parent().unwrap()).unwrap();
        symlink(&elsewhere, dir_link.parent().unwrap()).unwrap();
        // and a FIFO neither hangs the scan nor counts
        let fifo = path("fifo", "aaaaaaaaaaaaaaaa");
        std::fs::create_dir_all(fifo.parent().unwrap()).unwrap();
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);

        let m = sibling_manifests(&path("new", "aaaaaaaaaaaaaaaa"));
        assert_eq!(m, manifest_of(1));
        // the switch is strict, and the app's own manifest is never mixed with a sibling's
        assert!(seed_siblings_on(Some("1")));
        for v in [None, Some("0"), Some("yes")] {
            assert!(!seed_siblings_on(v), "{v:?}");
        }
        let own = sibling_manifests(&path("old", "aaaaaaaaaaaaaaaa"));
        assert!(own.is_empty(), "the app's own file is not its sibling");
    }

    #[test]
    fn store_entries_are_scoped_per_environment() {
        let root = tmp("scope");
        let home = root.join("home");
        let key = |scope| Key {
            app: "a".repeat(64),
            engine: "e".into(),
            gpu: "g".into(),
            scope,
        };
        let (ka, kb) = (
            key(Scope::Env("00112233445566aa".into())),
            key(Scope::Env("00112233445566bb".into())),
        );
        assert_ne!(ka.dir(&home), kb.dir(&home));
        assert_ne!(ka.manifest_path(&home), kb.manifest_path(&home));
        assert_eq!(key(Scope::Shared).dir(&home), key(Scope::Shared).dir(&home));
        // environment A (a poisoned install) promotes; B's fresh cache is not seeded from it
        let env_a = root.join("env-a");
        tree_with(&env_a, "com.codeweavers.CrossOver.wineloader");
        assert!(promote(&ka.dir(&home), &env_a).unwrap().is_some());
        let env_b = root.join("env-b");
        std::fs::create_dir_all(&env_b).unwrap();
        assert!(!seed(&kb.dir(&home), &env_b).unwrap(), "nothing crosses");
        assert!(!has_files(&env_b));
        // A's own next fresh cache is
        let env_a2 = root.join("env-a2");
        std::fs::create_dir_all(&env_a2).unwrap();
        assert!(seed(&ka.dir(&home), &env_a2).unwrap());
        // an id that is not a plain name never becomes a path
        let odd = key(Scope::Env("../../x".into())).dir(&home);
        assert!(odd.starts_with(home.join(STORE_DIR).join("env")));
        assert!(!odd.to_string_lossy().contains(".."));
        // the sweep: the old unscoped layout and dead environments' scopes go, live ones stay
        let legacy = home.join(STORE_DIR).join("a".repeat(32)).join("e/g");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(key(Scope::Shared).dir(&home)).unwrap();
        let live: std::collections::HashSet<String> =
            ["00112233445566bb".to_string()].into_iter().collect();
        std::fs::create_dir_all(kb.dir(&home)).unwrap();
        assert_eq!(sweep_store(&home, &live), 2);
        assert!(!legacy.exists() && !ka.dir(&home).exists());
        assert!(kb.dir(&home).exists() && key(Scope::Shared).dir(&home).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn planted_links_are_never_followed() {
        let root = tmp("links");
        let env = root.join("env");
        std::fs::create_dir_all(&env).unwrap();
        let victim = root.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        let store = root.join("store/app/pipelines.vpm");
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        std::fs::write(&store, manifest_of(2).encode()).unwrap();
        // the directory itself is a link to somewhere else: replaced by a real one
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, env.join(PIPELINES_DIR)).unwrap();
        let (dir, _) = seed_pipelines(&store, &env).unwrap();
        assert!(std::fs::symlink_metadata(&dir).unwrap().is_dir());
        assert!(!elsewhere.join("seed.vpm").exists());
        // seed.vpm planted as a link to a host file: replaced, the host file untouched
        std::fs::remove_file(dir.join("seed.vpm")).unwrap();
        std::os::unix::fs::symlink(&victim, dir.join("seed.vpm")).unwrap();
        seed_pipelines(&store, &env).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        assert!(
            !std::fs::symlink_metadata(dir.join("seed.vpm"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // a per-process manifest that is a link to a (valid) manifest elsewhere: refused
        let outside = root.join("outside.vpm");
        std::fs::write(&outside, manifest_of(9).encode()).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("200-0.vpm")).unwrap();
        let st = collect_pipelines(&store, &env).unwrap().unwrap();
        assert_eq!((st.files, st.refused), (0, 1));
        assert!(outside.exists(), "the link is removed, not its target");
        assert_eq!(store_manifest(&store), manifest_of(2));
        let _ = std::fs::remove_dir_all(&root);
    }
}
