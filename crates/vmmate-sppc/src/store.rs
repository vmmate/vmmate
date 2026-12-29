//! The local licence store and the SL* query semantics on safe types (host-testable).
//!
//! A directory (per environment: `%ProgramData%\vmmate\spp` in the prefix) holds
//! - `<fileId>.xrm-ms`: an installed licence file, byte for byte as the caller gave it; the file id
//!   is name-based on the bytes, so installing the same file again is idempotent;
//! - `<pkeyId>.pkey`: an installed proof of purchase as two lines (`alg=`, `partial=` the last
//!   five characters). Neither the key nor a hash of it is stored: the id is derived from the key
//!   with a random per-store salt (`salt`), only so that installing the same key again is
//!   idempotent.
//!
//! Wine shows Unix symlinks as regular files, so file-type checks cannot see a planted link: every
//! file the store creates is created with `create_new` (O_EXCL), after removing a stale name
//! (which removes a link itself, never its target), and renames replace names, not targets.
//! Reads cannot refuse a link from PE code (Win32 has no O_NOFOLLOW for a Unix symlink Wine
//! shows as a file), so a read through a planted link reads its target: every read is bounded
//! ([`read_bounded`]: a link to an endless device or a huge file costs at most the cap), parsed
//! as untrusted data, and discloses nothing the planter could not read itself (the store is in
//! the environment's own drive, writable only by its own processes).
//!
//! Writers in one process are serialized by a store mutex; writers in different processes are
//! safe because names are content-addressed (same bytes, same name) and temporary names are
//! unique per (process, thread, call), and the key-id salt is published with a link that fails
//! when a salt exists, after which every writer reads the one that won.
//!
//! Honesty rules: nothing here evaluates licence policy, checks a
//! signature, decodes or validates a product key, or talks to a server. Every installed SKU is
//! reported UNLICENSED and no right is ever granted; queries answer only what the installed
//! files declare about themselves.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::guid::Guid;
use crate::hr;
use crate::xrml::{self, License};

/// Largest licence blob accepted (Office's pkeyconfig-office.xrm-ms is 1.4 MB).
pub const MAX_BLOB: usize = 8 << 20;
/// Licence files in one store.
pub const MAX_FILES: usize = 4096;
/// Bytes of licence files in one store.
pub const MAX_STORE_BYTES: u64 = 256 << 20;
/// Proofs of purchase in one store.
pub const MAX_PKEYS: usize = 256;
/// Longest product key or algorithm name accepted, in characters.
pub const MAX_KEY: usize = 256;

const LICENSE_EXT: &str = "xrm-ms";
const PKEY_EXT: &str = "pkey";

/// SLIDTYPE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdType {
    Application,
    ProductSku,
    LicenseFile,
    License,
    Pkey,
    AllLicenses,
    AllLicenseFiles,
    StoreToken,
}

impl IdType {
    pub fn from_raw(v: u32) -> Option<IdType> {
        Some(match v {
            0 => IdType::Application,
            1 => IdType::ProductSku,
            2 => IdType::LicenseFile,
            3 => IdType::License,
            4 => IdType::Pkey,
            5 => IdType::AllLicenses,
            6 => IdType::AllLicenseFiles,
            7 => IdType::StoreToken,
            _ => return None,
        })
    }
}

/// One installed proof of purchase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pkey {
    pub id: Guid,
    pub algorithm: String,
    pub partial: String,
}

/// Parsed licence files, shared by every handle of the process and keyed by (size, mtime) so a
/// file another process replaced is parsed again.
type Cache = HashMap<PathBuf, (u64, Option<SystemTime>, Arc<Vec<License>>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
/// Serializes this process's writers (install, uninstall, salt creation).
static WRITE: Mutex<()> = Mutex::new(());
/// Cap on the summed size of the files whose parse the cache holds; files past it are not cached.
const MAX_CACHE_BYTES: u64 = 32 << 20;

pub(crate) fn cache_insert(
    path: PathBuf,
    len: u64,
    mtime: Option<SystemTime>,
    lic: Arc<Vec<License>>,
) {
    let mut g = lock(&CACHE);
    let c = g.get_or_insert_with(HashMap::new);
    c.remove(&path);
    // full: this file is parsed again on each snapshot, the cached ones stay (no thrash)
    let held: u64 = c.values().map(|(l, _, _)| *l).sum();
    if held + len <= MAX_CACHE_BYTES {
        c.insert(path, (len, mtime, lic));
    }
}

#[cfg(test)]
pub(crate) fn cache_bytes() -> u64 {
    lock(&CACHE)
        .as_ref()
        .map_or(0, |c| c.values().map(|(l, _, _)| *l).sum())
}

#[cfg(test)]
pub(crate) fn cache_has_dir(dir: &Path) -> usize {
    lock(&CACHE)
        .as_ref()
        .map_or(0, |c| c.keys().filter(|k| k.parent() == Some(dir)).count())
}

/// Creates `path` exclusively (O_EXCL), first removing a stale entry of that name: a link planted
/// there is removed, never followed.
pub(crate) fn create_exclusive(path: &Path) -> std::io::Result<std::fs::File> {
    let open = || {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    };
    match open() {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(path)?;
            open()
        }
        r => r,
    }
}

/// Reads at most `max` bytes of `path` (more is an error: the caller treats the file as invalid).
pub(crate) fn read_bounded(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut v = Vec::new();
    std::fs::File::open(path)?
        .take(max + 1)
        .read_to_end(&mut v)?;
    if v.len() as u64 > max {
        return Err(std::io::Error::other("file too large"));
    }
    Ok(v)
}

/// A temporary name unique to this process, thread and call.
fn tmp_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let t = format!("{:?}", std::thread::current().id());
    let t: String = t.chars().filter(char::is_ascii_digit).collect();
    format!("tmp-{}-{t}-{n}", std::process::id())
}

/// 32 bytes from the OS random source (BCryptGenRandom on Windows, getentropy on the host).
fn os_random() -> Option<[u8; 32]> {
    let mut b = [0u8; 32];
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        unsafe extern "system" {
            fn BCryptGenRandom(
                alg: *mut core::ffi::c_void,
                buf: *mut u8,
                n: u32,
                flags: u32,
            ) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;
        // SAFETY: a 32-byte buffer; no algorithm handle with the system-preferred flag.
        let st = unsafe {
            BCryptGenRandom(
                core::ptr::null_mut(),
                b.as_mut_ptr(),
                32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        (st == 0).then_some(b)
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn getentropy(buf: *mut core::ffi::c_void, n: usize) -> i32;
        }
        // SAFETY: a 32-byte buffer (getentropy takes up to 256).
        let r = unsafe { getentropy(b.as_mut_ptr().cast(), 32) };
        (r == 0).then_some(b)
    }
    #[cfg(not(any(windows, unix)))]
    {
        None
    }
}

/// Removes the oldest `trace-*.log` files of `dir` beyond the newest `keep` or past `cap` bytes
/// in total (newest first). Only regular-looking files with that name are touched.
pub fn prune_traces(dir: &Path, keep: usize, cap: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut v: Vec<(Option<SystemTime>, u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let n = name.to_str()?;
            if !(n.starts_with("trace-") && n.ends_with(".log")) {
                return None;
            }
            let md = std::fs::symlink_metadata(e.path()).ok()?;
            Some((md.modified().ok(), md.len(), e.path()))
        })
        .take(4 * MAX_FILES)
        .collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut total = 0u64;
    for (i, (_, len, p)) in v.into_iter().enumerate() {
        total = total.saturating_add(len);
        if i >= keep || total > cap {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn io_hr(e: &std::io::Error) -> u32 {
    if let Some(c) = e.raw_os_error()
        && cfg!(windows)
    {
        return hr::from_win32(c as u32);
    }
    match e.kind() {
        std::io::ErrorKind::NotFound => hr::from_win32(2),
        std::io::ErrorKind::PermissionDenied => hr::E_ACCESSDENIED,
        _ => hr::E_FAIL,
    }
}

pub struct Store {
    dir: PathBuf,
}

/// The installed licence files at one moment.
pub struct Snapshot {
    pub files: Vec<(Guid, Arc<Vec<License>>)>,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Store {
        Store { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn entries(&self, ext: &str) -> Vec<(Guid, PathBuf, std::fs::Metadata)> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut v = Vec::new();
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some(ext) {
                continue;
            }
            let Some(id) = p.file_stem().and_then(|s| s.to_str()).and_then(Guid::parse) else {
                continue;
            };
            // never follow a link someone put into the store
            let Ok(md) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if !md.is_file() {
                continue;
            }
            v.push((id, p, md));
            if v.len() > MAX_FILES {
                break;
            }
        }
        v.sort_by_key(|(id, _, _)| *id);
        v
    }

    /// Writes `data` to `name` atomically (a temporary file in the store, then a rename).
    fn write_atomic(&self, name: &str, data: &[u8]) -> Result<(), u32> {
        std::fs::create_dir_all(&self.dir).map_err(|e| io_hr(&e))?;
        let tmp = self.dir.join(format!("{name}.{}", tmp_suffix()));
        let fin = self.dir.join(name);
        let w = create_exclusive(&tmp).and_then(|mut f| {
            use std::io::Write;
            f.write_all(data)
        });
        if let Err(e) = w {
            let _ = std::fs::remove_file(&tmp);
            return Err(io_hr(&e));
        }
        std::fs::rename(&tmp, &fin).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            io_hr(&e)
        })
    }

    /// SLInstallLicense: the licence file id.
    pub fn install_license(&self, blob: &[u8]) -> Result<Guid, u32> {
        let _w = lock(&WRITE);
        if blob.is_empty() {
            return Err(hr::E_INVALIDARG);
        }
        if blob.len() > MAX_BLOB {
            return Err(hr::SL_E_INVALID_LICENSE);
        }
        let lic = xrml::parse(blob).ok_or(hr::SL_E_INVALID_LICENSE)?;
        let id = Guid::named(b"license-file", blob);
        let name = format!("{}.{LICENSE_EXT}", id.file_stem());
        let have = self.entries(LICENSE_EXT);
        if have.iter().any(|(i, _, _)| *i == id) {
            return Ok(id);
        }
        let bytes: u64 = have.iter().map(|(_, _, m)| m.len()).sum();
        if have.len() >= MAX_FILES || bytes + blob.len() as u64 > MAX_STORE_BYTES {
            return Err(hr::from_win32(112)); // ERROR_DISK_FULL
        }
        self.write_atomic(&name, blob)?;
        let path = self.dir.join(&name);
        if let Ok(md) = std::fs::metadata(&path) {
            cache_insert(path, md.len(), md.modified().ok(), Arc::new(lic));
        }
        Ok(id)
    }

    /// SLUninstallLicense.
    pub fn uninstall_license(&self, id: &Guid) -> Result<(), u32> {
        let _w = lock(&WRITE);
        let p = self.dir.join(format!("{}.{LICENSE_EXT}", id.file_stem()));
        match std::fs::symlink_metadata(&p) {
            Ok(md) if md.is_file() => {}
            _ => return Err(hr::SL_E_VALUE_NOT_FOUND),
        }
        std::fs::remove_file(&p).map_err(|e| io_hr(&e))?;
        if let Some(c) = lock(&CACHE).as_mut() {
            c.remove(&p);
        }
        Ok(())
    }

    /// The installed licence files, parsed (through the process-wide cache).
    pub fn snapshot(&self) -> Snapshot {
        let mut files = Vec::new();
        let entries = self.entries(LICENSE_EXT);
        // evict this store's entries whose file is gone (uninstalled by another process)
        if let Some(c) = lock(&CACHE).as_mut() {
            c.retain(|k, _| {
                k.parent() != Some(self.dir.as_path()) || entries.iter().any(|(_, p, _)| p == k)
            });
        }
        for (id, p, md) in entries {
            let (len, mtime) = (md.len(), md.modified().ok());
            let cached = lock(&CACHE)
                .as_ref()
                .and_then(|c| c.get(&p))
                .filter(|(l, m, _)| *l == len && *m == mtime)
                .map(|(_, _, v)| v.clone());
            let lic = match cached {
                Some(v) => v,
                None => {
                    if len > MAX_BLOB as u64 {
                        continue;
                    }
                    let Ok(b) = read_bounded(&p, MAX_BLOB as u64) else {
                        continue;
                    };
                    let Some(v) = xrml::parse(&b) else { continue };
                    let v = Arc::new(v);
                    cache_insert(p, len, mtime, v.clone());
                    v
                }
            };
            files.push((id, lic));
        }
        Snapshot { files }
    }

    /// SLInstallProofOfPurchase: records the key (never the key itself, see the module doc).
    pub fn install_pkey(&self, algorithm: &str, key: &str) -> Result<Guid, u32> {
        let key = key.trim();
        if key.is_empty()
            || algorithm.is_empty()
            || key.chars().count() > MAX_KEY
            || algorithm.chars().count() > MAX_KEY
            || key.chars().any(char::is_control)
            || algorithm.chars().any(char::is_control)
        {
            return Err(hr::E_INVALIDARG);
        }
        let norm = key.to_ascii_uppercase();
        let _w = lock(&WRITE);
        let mut material = self.salt()?;
        material.extend_from_slice(algorithm.as_bytes());
        material.push(0);
        material.extend_from_slice(norm.as_bytes());
        let id = Guid::named(b"pkey", &material);
        let have = self.entries(PKEY_EXT);
        if have.iter().any(|(i, _, _)| *i == id) {
            return Ok(id);
        }
        if have.len() >= MAX_PKEYS {
            return Err(hr::from_win32(112));
        }
        let chars: Vec<char> = norm.chars().collect();
        let partial: String = chars[chars.len().saturating_sub(5)..].iter().collect();
        let text = format!("alg={algorithm}\npartial={partial}\n");
        self.write_atomic(&format!("{}.{PKEY_EXT}", id.file_stem()), text.as_bytes())?;
        Ok(id)
    }

    /// The store's random salt for key ids (created on first use; 32 bytes from the OS random
    /// source). Called with WRITE held. Published with a hard link, which fails when a salt
    /// exists, so concurrent first uses in several processes all end up with the same salt.
    fn salt(&self) -> Result<Vec<u8>, u32> {
        let p = self.dir.join("salt");
        let read = || read_bounded(&p, 64).ok().filter(|b| b.len() == 32);
        if let Some(b) = read() {
            return Ok(b);
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| io_hr(&e))?;
        let b = os_random().ok_or(hr::E_FAIL)?;
        let tmp = self.dir.join(format!("salt.{}", tmp_suffix()));
        let w = create_exclusive(&tmp).and_then(|mut f| {
            use std::io::Write;
            f.write_all(&b)?;
            f.sync_all()
        });
        if let Err(e) = w {
            let _ = std::fs::remove_file(&tmp);
            return Err(io_hr(&e));
        }
        let linked = std::fs::hard_link(&tmp, &p);
        if let Some(won) = read() {
            let _ = std::fs::remove_file(&tmp);
            return Ok(won);
        }
        // a salt file of the wrong size (damaged): replace it
        let r = match linked {
            Ok(()) => Ok(()),
            Err(_) => std::fs::rename(&tmp, &p).map_err(|e| io_hr(&e)),
        };
        let _ = std::fs::remove_file(&tmp);
        r?;
        read().ok_or(hr::E_FAIL)
    }

    /// SLUninstallProofOfPurchase.
    pub fn uninstall_pkey(&self, id: &Guid) -> Result<(), u32> {
        let _w = lock(&WRITE);
        let p = self.dir.join(format!("{}.{PKEY_EXT}", id.file_stem()));
        match std::fs::symlink_metadata(&p) {
            Ok(md) if md.is_file() => {}
            _ => return Err(hr::SL_E_PKEY_NOT_INSTALLED),
        }
        std::fs::remove_file(&p).map_err(|e| io_hr(&e))
    }

    pub fn pkeys(&self) -> Vec<Pkey> {
        let mut v = Vec::new();
        for (id, p, md) in self.entries(PKEY_EXT) {
            if md.len() > 4096 {
                continue;
            }
            let Ok(t) = read_bounded(&p, 4096).map(|b| String::from_utf8_lossy(&b).into_owned())
            else {
                continue;
            };
            let field = |k: &str| {
                t.lines()
                    .find_map(|l| l.strip_prefix(k))
                    .map(str::to_owned)
                    .unwrap_or_default()
            };
            v.push(Pkey {
                id,
                algorithm: field("alg="),
                partial: field("partial="),
            });
        }
        v
    }

    /// SLGetPKeyInformation: only what was recorded.
    pub fn pkey_info(&self, id: &Guid, name: &str) -> Result<String, u32> {
        let k = self
            .pkeys()
            .into_iter()
            .find(|k| k.id == *id)
            .ok_or(hr::SL_E_PKEY_NOT_INSTALLED)?;
        if name.eq_ignore_ascii_case("PartialProductKey") && !k.partial.is_empty() {
            Ok(k.partial)
        } else {
            // DigitalPID, ProductSkuId, Channel, ...: would need the key decoded against
            // pkeyconfig, which this store never does
            Err(hr::SL_E_VALUE_NOT_FOUND)
        }
    }
}

/// SL_LICENSING_STATUS values.
pub const SL_LICENSING_STATUS_UNLICENSED: u32 = 0;

impl Snapshot {
    fn licenses(&self) -> impl Iterator<Item = (&Guid, &License)> {
        self.files
            .iter()
            .flat_map(|(f, l)| l.iter().map(move |x| (f, x)))
    }

    /// Installed SKUs, optionally of one application and/or one SKU id.
    pub fn skus(&self, app: Option<&Guid>, sku: Option<&Guid>) -> Vec<Guid> {
        let mut set = BTreeSet::new();
        for (_, l) in self.licenses() {
            let Some(s) = l.guid("productSkuId") else {
                continue;
            };
            if sku.is_some_and(|x| *x != s) {
                continue;
            }
            if let Some(a) = app
                && l.guid("applicationId") != Some(*a)
            {
                continue;
            }
            set.insert(s);
        }
        set.into_iter().collect()
    }

    /// SLGetSLIDList (the combinations Microsoft documents, plus "all" for the ALL_* types). An
    /// empty answer is SL_E_VALUE_NOT_FOUND.
    pub fn slid_list(&self, q: IdType, qid: Option<&Guid>, r: IdType) -> Result<Vec<Guid>, u32> {
        use IdType::*;
        let mut set = BTreeSet::new();
        match (q, qid, r) {
            (Application, None, Application) => {
                set.extend(self.licenses().filter_map(|(_, l)| l.guid("applicationId")));
            }
            (ProductSku, Some(s), Application) => {
                for (_, l) in self.licenses() {
                    if l.guid("productSkuId") == Some(*s)
                        && let Some(a) = l.guid("applicationId")
                    {
                        set.insert(a);
                    }
                }
            }
            (ProductSku, None, ProductSku) => set.extend(self.skus(None, None)),
            (Application, Some(a), ProductSku) => set.extend(self.skus(Some(a), None)),
            // proofs of purchase are recorded, never decoded, so never bound to a SKU
            (ProductSku, Some(_), Pkey) => {}
            // not in Microsoft's table, but an installer asked for it in our runs: the licences
            // that declare this SKU
            (ProductSku, Some(s), License) => {
                for (_, l) in self.licenses() {
                    if l.guid("productSkuId") == Some(*s) {
                        set.insert(l.id);
                    }
                }
            }
            (ProductSku, Some(s), LicenseFile) => {
                for (f, l) in self.licenses() {
                    if l.guid("productSkuId") == Some(*s) {
                        set.insert(*f);
                    }
                }
            }
            (LicenseFile, Some(f), License) => {
                for (fid, l) in self.licenses() {
                    if fid == f {
                        set.insert(l.id);
                    }
                }
            }
            (License, Some(lid), LicenseFile) => {
                for (f, l) in self.licenses() {
                    if l.id == *lid {
                        set.insert(*f);
                    }
                }
            }
            (License, Some(lid), Application | ProductSku) => {
                // only token-activation licences answer these; none is ever installed here
                if self.licenses().any(|(_, l)| l.id == *lid) {
                    return Err(hr::SL_E_NOT_SUPPORTED);
                }
            }
            (AllLicenseFiles, _, LicenseFile) | (LicenseFile, None, LicenseFile) => {
                set.extend(self.files.iter().map(|(f, _)| *f));
            }
            (AllLicenses, _, License) | (License, None, License) => {
                set.extend(self.licenses().map(|(_, l)| l.id));
            }
            _ => return Err(hr::SL_E_NOT_SUPPORTED),
        }
        if set.is_empty() {
            Err(hr::SL_E_VALUE_NOT_FOUND)
        } else {
            Ok(set.into_iter().collect())
        }
    }

    /// SLGetLicenseInformation: an infoStr of an installed licence.
    pub fn license_info(&self, lid: &Guid, name: &str) -> Result<String, u32> {
        let l = self
            .licenses()
            .find(|(_, l)| l.id == *lid)
            .map(|(_, l)| l)
            .ok_or(hr::SL_E_VALUE_NOT_FOUND)?;
        l.get(name)
            .map(str::to_owned)
            .ok_or(hr::SL_E_VALUE_NOT_FOUND)
    }

    /// SLGetProductSkuInformation: "fileId" is the licence file that installed the SKU; any
    /// other name is an infoStr of one of the SKU's licences (the first that has it, licences in
    /// file-id order). A SKU no licence names is SL_E_PRODUCT_SKU_NOT_INSTALLED.
    pub fn sku_info(&self, sku: &Guid, name: &str) -> Result<String, u32> {
        let mut of_sku = self
            .licenses()
            .filter(|(_, l)| l.guid("productSkuId") == Some(*sku))
            .peekable();
        let Some((file, _)) = of_sku.peek() else {
            return Err(hr::SL_E_PRODUCT_SKU_NOT_INSTALLED);
        };
        if name.eq_ignore_ascii_case("fileId") {
            return Ok(file.braced());
        }
        of_sku
            .find_map(|(_, l)| l.get(name).map(str::to_owned))
            .ok_or(hr::SL_E_VALUE_NOT_FOUND)
    }

    /// SLConsumeRight: never granted (no policy evaluation, no activation).
    pub fn consume_right(&self, app: &Guid, sku: Option<&Guid>) -> u32 {
        if self.skus(Some(app), sku).is_empty() {
            hr::SL_E_PRODUCT_SKU_NOT_INSTALLED
        } else {
            hr::SL_E_RIGHT_NOT_GRANTED
        }
    }
}
