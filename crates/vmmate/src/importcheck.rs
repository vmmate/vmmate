//! Static import check (loader phase 2a, docs/designs/rust-loader.md): before an app runs,
//! plan its process start with `vmmate-pe` over the environment's own files (the exe's
//! directory, then System32/SysWOW64, then the engine's builtin PE DLLs) and turn what would
//! fail into structured gaps: missing DLLs (fatal at start), missing delay-load DLLs (fatal at
//! first call), symbols the DLLs do not export (Wine binds a crashing stub), wrong-architecture
//! DLLs on the path, API sets without a host, and import cycles among the app's own modules.
//!
//! Host side only and read-only: nothing runs, files are opened with O_NOFOLLOW and size caps.
//! Only the files a load would touch are read (static imports, then forwarder targets as the
//! planner asks for them), so a check costs a few milliseconds.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use vmmate_pe::Pe;
use vmmate_pe::apiset::{ApiSet, ApiSetMap};
use vmmate_pe::image::machine;
use vmmate_pe::imports::{DelayImports, Imports};
use vmmate_pe::plan::{Config, Diagnostic, Dir, Limits, ModuleId, Planner};

use crate::error::{Error, Result};
use crate::gap::{Gap, GapKind, steps};

const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
/// Largest image read (the biggest real DLLs, e.g. libcef/xul, are ~200-300 MB).
const MAX_IMAGE: u64 = 1 << 30;
/// Largest API-set schema DLL read (the engine's is about 100 KB).
const MAX_SCHEMA: u64 = 16 << 20;
/// Planner passes (each adds the forwarder targets the previous one asked for).
const MAX_PASSES: usize = 8;
/// Windows' KnownDLLs (always System32, never the app directory).
const KNOWN_DLLS: &[&str] = &[
    "advapi32.dll",
    "clbcatq.dll",
    "combase.dll",
    "comdlg32.dll",
    "coml2.dll",
    "difxapi.dll",
    "gdi32.dll",
    "gdiplus.dll",
    "imagehlp.dll",
    "imm32.dll",
    "kernel32.dll",
    "kernelbase.dll",
    "msctf.dll",
    "msvcrt.dll",
    "normaliz.dll",
    "nsi.dll",
    "ntdll.dll",
    "ole32.dll",
    "oleaut32.dll",
    "psapi.dll",
    "rpcrt4.dll",
    "sechost.dll",
    "setupapi.dll",
    "shcore.dll",
    "shell32.dll",
    "shlwapi.dll",
    "user32.dll",
    "wldap32.dll",
    "wow64.dll",
    "ws2_32.dll",
];

/// One directory on the search path, e.g. ("app", drive_c/apps/x).
#[derive(Clone, Debug)]
pub struct SearchDir {
    pub label: &'static str,
    pub path: PathBuf,
}

/// The search path for an exe inside an environment: its own directory, the prefix's
/// System32 (SysWOW64 for 32-bit exes in a 64-bit prefix), then the engine's builtins.
pub fn search_dirs(
    env_dir: &Path,
    exe_host: &Path,
    exe_machine: u16,
    prefix_arch: &str,
    builtin: Option<PathBuf>,
) -> Vec<SearchDir> {
    let win = env_dir.join("drive_c/windows");
    let sys = if exe_machine == machine::I386 && prefix_arch != "win32" {
        ("syswow64", win.join("syswow64"))
    } else {
        ("system32", win.join("system32"))
    };
    let mut v = vec![
        SearchDir {
            label: "app",
            path: exe_host.parent().unwrap_or(env_dir).to_path_buf(),
        },
        SearchDir {
            label: sys.0,
            path: sys.1,
        },
    ];
    if let Some(b) = builtin {
        v.push(SearchDir {
            label: "builtin",
            path: b,
        });
    }
    v
}

#[derive(Debug, Clone, Serialize)]
pub struct ModuleInfo {
    pub name: String,
    /// Search-path label it came from ("exe", "app", "system32", "syswow64", "builtin").
    pub from: &'static str,
    pub imports_bound: u32,
    pub imports_missing: u32,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Summary {
    pub missing_dlls: usize,
    pub missing_delay_dlls: usize,
    pub missing_symbols_in_app: u32,
    /// Missing symbols between the engine's own DLLs (Wine stubs; not the app's problem).
    pub missing_symbols_in_system: u32,
    pub wrong_arch_dlls: usize,
    /// The engine's plain ARM64 DLLs an x86-64 process maps (loadable, not callable from x64).
    pub arm64_only_dlls: usize,
    pub apiset_unresolved: usize,
    pub app_import_cycles: usize,
    pub bad_images: usize,
    /// Delay-import tables that cannot be read from the file (packed exes such as UPX keep
    /// them in zero-fill sections their stub unpacks): the loader never reads them, so they
    /// are no gap.
    pub unreadable_delay_tables: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub machine: &'static str,
    /// False when a static import cannot be loaded: the process cannot start.
    pub loadable: bool,
    pub modules: Vec<ModuleInfo>,
    pub gaps: Vec<Gap>,
    pub summary: Summary,
    pub files_read: usize,
    pub bytes_read: u64,
    pub planner_passes: usize,
    /// Side-by-side redirections applied (the exe's manifest asks for comctl32 v6).
    pub redirects: Vec<String>,
    pub us: u64,
}

fn machine_name(m: u16) -> &'static str {
    match m {
        machine::I386 => "i386",
        machine::AMD64 => "x86_64",
        machine::ARM64 => "arm64",
        machine::ARMNT => "arm",
        _ => "unknown",
    }
}

/// Lower-case, trailing spaces trimmed, `.dll` appended without an extension; None for paths.
fn normalize(raw: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(raw);
    let s = s.trim_end_matches(' ').to_ascii_lowercase();
    if s.is_empty() || s.len() > 256 || s.contains(['\\', '/', ':']) {
        return None;
    }
    Some(if s.contains('.') { s } else { s + ".dll" })
}

/// Files read so far, per search-path index, plus a lower-case listing of each directory.
struct Store {
    dirs: Vec<SearchDir>,
    listing: Vec<HashMap<String, String>>,
    files: Vec<BTreeMap<String, Image>>,
    probed: BTreeSet<String>,
    /// Activation-context redirections (name -> file), stored as System32 entries.
    redirect: HashMap<String, PathBuf>,
    machine: u16,
    bytes: u64,
    nfiles: usize,
}

/// The view a process of `machine` loads `pe` through, or `None` when it skips the image (the
/// wrong architecture). An x86-64 process also loads ARM64X hybrids, through their ARM64EC view
/// (machine AMD64, EC imports/exports): on ARM64 Windows and our arm64 engines, the Visual C++
/// redistributable's vcruntime140/msvcp140 are ARM64X and vcruntime140_1 is ARM64EC (machine
/// AMD64 in its header), for x64 programs too.
fn view_for<'a>(pe: &Pe<'a>, machine: u16) -> Option<Pe<'a>> {
    if pe.machine == machine {
        return Some(pe.clone());
    }
    if machine == machine::AMD64 {
        return vmmate_pe::arm64x::ec_view(pe).filter(|v| v.machine == machine::AMD64);
    }
    None
}

/// A plain ARM64 image (no ARM64EC view) in one of the engine's folders (System32, the
/// builtins), seen by an x86-64 process. Windows would skip it; our arm64 engines' loader maps
/// it, so the process starts: Inkscape 1.4.4's x64 libharfbuzz-0.dll imports the engine's plain
/// ARM64 usp10.dll and exports PNGs. x86-64 code has no ARM64EC thunks into it, so it
/// is loadable but not callable from x64: an `arm64_only_dll` warning, not a missing DLL.
fn arm64_only_for_x64(pe: &Pe<'_>, machine: u16, label: &str) -> bool {
    machine == machine::AMD64
        && label != "app"
        && pe.machine == machine::ARM64
        && view_for(pe, machine).is_none()
}

/// `bytes` with its COFF header's machine set to `m` (the planner then binds the image like
/// one of that machine; only exports and imports are read, never code).
fn with_machine(bytes: &[u8], m: u16) -> Vec<u8> {
    let mut v = bytes.to_vec();
    let at = u32::from_le_bytes([v[0x3c], v[0x3d], v[0x3e], v[0x3f]]) as usize + 4;
    v[at..at + 2].copy_from_slice(&m.to_le_bytes());
    v
}

impl Store {
    fn new(dirs: Vec<SearchDir>, machine: u16) -> Self {
        let listing = dirs
            .iter()
            .map(|d| {
                std::fs::read_dir(&d.path)
                    .map(|it| {
                        it.flatten()
                            .filter_map(|e| e.file_name().into_string().ok())
                            .map(|n| (n.to_ascii_lowercase(), n))
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect();
        let n = dirs.len();
        Store {
            dirs,
            listing,
            files: (0..n).map(|_| BTreeMap::new()).collect(),
            probed: BTreeSet::new(),
            redirect: HashMap::new(),
            machine,
            bytes: 0,
            nfiles: 0,
        }
    }

    /// Read `name` (normalised, API sets applied) from the search path: every candidate up to
    /// and including the first of the right machine (the planner skips the others, as Windows
    /// does). Returns the bytes' location of the match for import discovery.
    fn probe(&mut self, name: &str) -> Option<(usize, String)> {
        if !self.probed.insert(name.to_string()) {
            return None;
        }
        if let Some(path) = self.redirect.get(name).cloned()
            && let Ok((bytes, read)) = read_image(&path, false)
        {
            self.bytes += read;
            self.nfiles += 1;
            let ok = Pe::parse(&bytes).is_ok_and(|p| view_for(&p, self.machine).is_some());
            self.files[1.min(self.dirs.len() - 1)].insert(name.to_string(), bytes);
            if ok {
                return Some((1.min(self.dirs.len() - 1), name.to_string()));
            }
        }
        let known = KNOWN_DLLS.contains(&name);
        for d in 0..self.dirs.len() {
            if known && d == 0 {
                continue;
            }
            let Some(real) = self.listing[d].get(name) else {
                continue;
            };
            let path = self.dirs[d].path.join(real);
            let Ok((bytes, read)) = read_image(&path, false) else {
                continue;
            };
            self.bytes += read;
            self.nfiles += 1;
            let ok = Pe::parse(&bytes).is_ok_and(|p| {
                view_for(&p, self.machine).is_some()
                    || arm64_only_for_x64(&p, self.machine, self.dirs[d].label)
            });
            self.files[d].insert(name.to_string(), bytes);
            if ok {
                return Some((d, name.to_string()));
            }
        }
        None
    }

    /// Breadth-first: `roots` and their static imports (plus delay imports of app modules).
    fn read_closure(&mut self, roots: &[String], apiset: &ApiSetMap) {
        let mut queue: Vec<(usize, String)> = Vec::new();
        for r in roots {
            if let Some(hit) = self.probe(r) {
                queue.push(hit);
            }
        }
        while let Some((d, name)) = queue.pop() {
            let mut next = Vec::new();
            let (machine, label) = (self.machine, self.dirs[d].label);
            if let Some(pe) = Pe::parse(&self.files[d][&name]).ok().and_then(|p| {
                view_for(&p, machine)
                    .or_else(|| arm64_only_for_x64(&p, machine, label).then_some(p))
            }) {
                let host = name.as_bytes();
                let mut add = |raw: &[u8]| {
                    if let Some(n) = normalize(raw) {
                        match apiset.resolve(n.as_bytes(), host) {
                            ApiSet::NotApiSet => next.push(n),
                            ApiSet::Target(t) => next.push(String::from_utf8_lossy(t).into()),
                            ApiSet::Missing | ApiSet::NoHost => {}
                        }
                    }
                };
                for i in Imports::new(&pe).flatten() {
                    add(i.dll);
                }
                if d == 0 {
                    for i in DelayImports::new(&pe).flatten() {
                        add(i.dll);
                    }
                }
            }
            for n in next {
                if let Some(hit) = self.probe(&n) {
                    queue.push(hit);
                }
            }
        }
    }
}

/// An image buffer of its own anonymous mapping: the pages the reads skip stay untouched
/// zero pages, and drop unmaps it, so the memory is back with the system at once. A heap
/// `vec![0; len]` looked the same but was not: macOS malloc reuses freed large blocks and
/// zero-fills them (calloc on a recycled block), so every byte of every DLL went dirty, and
/// the freed blocks stayed in the controller's footprint (one 32-bit Delphi app launch check left
/// ~25-30 MB behind, three forks ~75-90 MB; v1-perf).
struct Image {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: Image owns its mapping exclusively (like a Box<[u8]>); nothing else aliases it.
unsafe impl Send for Image {}

impl Image {
    fn zeroed(len: usize) -> Result<Self> {
        if len == 0 {
            return Ok(Image {
                ptr: std::ptr::NonNull::<u8>::dangling().as_ptr(),
                len: 0,
            });
        }
        // SAFETY: a fresh private anonymous mapping; no address hint, no file.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(Error::io(
                "map image buffer",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(Image { ptr: p.cast(), len })
    }
}

impl std::ops::Deref for Image {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: ptr is valid for len bytes (mapped read/write, or dangling with len 0)
        // for the lifetime of self.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl std::ops::DerefMut for Image {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in deref, and &mut self makes this the only reference.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        if self.len > 0 {
            // SAFETY: the mapping made in zeroed(), unmapped once.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
        }
    }
}

/// Read a DLL for planning: headers, every section holding a loader directory (exports,
/// imports, IAT, delay imports, TLS, load config), and the other non-code sections except
/// debug info (`.debug*`, long `/N` names) and resources, where import names and forwarder
/// strings may live. Code, DWARF and icons are never read: skipped ranges stay zero in a
/// lazily zeroed buffer (`Image`), so a DLL costs a fraction of its size (Qt/Chromium DLLs are mostly
/// code, Wine's builtins mostly DWARF). Returns the image and the bytes actually read.
/// O_NOFOLLOW, size-capped.
/// `resources`: also read `.rsrc` (the exe, for its manifest).
fn read_image(path: &Path, resources: bool) -> Result<(Image, u64)> {
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| Error::io_path("open", path, e))?;
    let meta = f.metadata().map_err(|e| Error::io_path("stat", path, e))?;
    if !meta.file_type().is_file() {
        return Err(Error::PolicyViolation(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let len = meta.len();
    if len > MAX_IMAGE {
        return Err(Error::DiskQuota(format!(
            "{} is {len} bytes",
            path.display()
        )));
    }
    let len = len as usize;
    let mut buf = Image::zeroed(len)?;
    let full = |mut buf: Image| -> Result<(Image, u64)> {
        f.read_exact_at(&mut buf, 0)
            .map_err(|e| Error::io_path("read", path, e))?;
        Ok((buf, len as u64))
    };
    const HEAD: usize = 64 << 10;
    if len <= 4 * HEAD {
        return full(buf);
    }
    f.read_exact_at(&mut buf[..HEAD], 0)
        .map_err(|e| Error::io_path("read", path, e))?;
    let ranges: Vec<(usize, usize)> = match Pe::parse(&buf) {
        Ok(pe) => {
            let dirs: Vec<u32> = [0, 1, 9, 10, 12, 13]
                .iter()
                .filter_map(|&i| pe.dir(i).map(|d| d.rva))
                .collect();
            pe.sections()
                .iter()
                .filter(|s| {
                    let (va, end) = (s.virtual_address, s.virtual_address + s.mapped_size());
                    let n = s.name_str();
                    dirs.iter().any(|&r| r >= va && r < end)
                        || !(s.characteristics & SCN_MEM_EXECUTE != 0
                            || n.starts_with(b".debug")
                            || n.starts_with(b"/")
                            || (n == b".rsrc" && !resources))
                })
                .map(|s| pe.raw_extent(s))
                .collect()
        }
        Err(_) => return full(buf), // let the planner report exactly what is wrong
    };
    let mut read = HEAD as u64;
    for (off, n) in ranges {
        let end = (off + n).min(len);
        if end <= off.max(HEAD) {
            continue;
        }
        let start = off.max(HEAD);
        f.read_exact_at(&mut buf[start..end], start as u64)
            .map_err(|e| Error::io_path("read", path, e))?;
        read += (end - start) as u64;
    }
    Ok((buf, read))
}

/// Read a PE file's machine and imported DLL names (normal + delay imports, lower case) from
/// an already-open regular file, reading only headers and import-bearing / non-code sections
/// into a lazily-zeroed mapping, bounded by `*budget` bytes (decremented by bytes actually read).
/// Returns `None` if not a PE, oversize, or reading would exceed `*budget`.
pub(crate) fn pe_machine_and_imports_file(
    f: &std::fs::File,
    budget: &mut u64,
) -> Option<(u16, Vec<String>)> {
    use std::os::unix::fs::FileExt;
    const HEAD: usize = 64 << 10;
    let meta = f.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_IMAGE || meta.len() < 64 {
        return None;
    }
    let len = meta.len() as usize;
    let collect = |pe: &Pe<'_>| {
        let mut out: Vec<String> = Imports::new(pe)
            .flatten()
            .map(|i| String::from_utf8_lossy(i.dll).to_ascii_lowercase())
            .collect();
        out.extend(
            DelayImports::new(pe)
                .flatten()
                .map(|i| String::from_utf8_lossy(i.dll).to_ascii_lowercase()),
        );
        (pe.machine, out)
    };
    if len <= 4 * HEAD {
        let need = len as u64;
        if need > *budget {
            return None;
        }
        let mut buf = Image::zeroed(len).ok()?;
        f.read_exact_at(&mut buf, 0).ok()?;
        *budget -= need;
        let pe = Pe::parse(&buf).ok()?;
        return Some(collect(&pe));
    }
    if (HEAD as u64) > *budget {
        return None;
    }
    let mut buf = Image::zeroed(len).ok()?;
    f.read_exact_at(&mut buf[..HEAD], 0).ok()?;
    *budget -= HEAD as u64;
    let mut ranges: Vec<(usize, usize)> = {
        let pe = Pe::parse(&buf).ok()?;
        let dirs: Vec<u32> = [
            vmmate_pe::image::dir::IMPORT,
            vmmate_pe::image::dir::DELAY_IMPORT,
        ]
        .iter()
        .filter_map(|&i| pe.dir(i).map(|d| d.rva))
        .collect();
        if dirs.is_empty() {
            return Some((pe.machine, Vec::new()));
        }
        pe.sections()
            .iter()
            .filter(|s| {
                let (va, end) = (
                    s.virtual_address,
                    s.virtual_address.saturating_add(s.mapped_size()),
                );
                let n = s.name_str();
                dirs.iter().any(|&r| r >= va && r < end)
                    || !(s.characteristics & SCN_MEM_EXECUTE != 0
                        || n.starts_with(b".debug")
                        || n.starts_with(b"/")
                        || n == b".rsrc")
            })
            .map(|s| {
                let (off, n) = pe.raw_extent(s);
                (off.max(HEAD), off.saturating_add(n).min(len))
            })
            .filter(|(s, e)| e > s)
            .collect()
    };
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    for (start, end) in merged {
        let need = (end - start) as u64;
        if need > *budget {
            return None;
        }
        f.read_exact_at(&mut buf[start..end], start as u64).ok()?;
        *budget -= need;
    }
    let pe = Pe::parse(&buf).ok()?;
    Some(collect(&pe))
}

/// Export directory bytes read at most by [`arm64_chromium_broker`] (Chromium's ~3,000 names are
/// ~160 KiB); a larger directory is not a Chromium program's.
const MAX_BROKER_EXPORTS: usize = 4 << 20;

/// Whether the open file is an ARM64 Chromium sandbox broker: a native ARM64 program (Chrome,
/// Edge, an Electron app, a CEF host) that exports both `IsSandboxedProcess` and
/// `GetHandleVerifier`, as every Chromium-based executable does. Its sandbox cannot patch this
/// engine's ARM64 system call stubs (runtime.rs `chromium_args`). Reads
/// the first 64 KiB and the export directory only; a regular file only; anything unreadable or
/// unexpected is `false`.
pub fn arm64_chromium_broker(f: &std::fs::File) -> bool {
    chromium_broker_machine(f) == Some(machine::ARM64)
}

/// Whether the open file is a Chromium sandbox broker of any machine (x64 Edge or Chrome
/// included), by the same two exports as [`arm64_chromium_broker`] (runtime.rs `browser_args`,
/// edgeac.rs: only Edge's own program gets Edge's renderer switch).
pub fn chromium_broker(f: &std::fs::File) -> bool {
    chromium_broker_machine(f).is_some()
}

/// The machine of a Chromium sandbox broker (both exports), None for anything else.
fn chromium_broker_machine(f: &std::fs::File) -> Option<u16> {
    use std::os::unix::fs::FileExt;
    const HEAD: usize = 64 << 10;
    let Ok(meta) = f.metadata() else {
        return None;
    };
    if !meta.file_type().is_file() || meta.len() > MAX_IMAGE || meta.len() < 64 {
        return None;
    }
    let len = meta.len() as usize;
    let Ok(mut buf) = Image::zeroed(len) else {
        return None;
    };
    let head = len.min(HEAD);
    if f.read_exact_at(&mut buf[..head], 0).is_err() {
        return None;
    }
    // the export directory's file range, from the headers alone
    let (off, size, m) = {
        let Ok(pe) = Pe::parse(&buf) else {
            return None;
        };
        let d = pe.dir(vmmate_pe::image::dir::EXPORT)?;
        let size = d.size as usize;
        if size > MAX_BROKER_EXPORTS {
            return None;
        }
        let Ok(off) = pe.rva_to_off(d.rva, size, "export directory") else {
            return None;
        };
        (off, size, pe.machine)
    };
    let end = off.saturating_add(size).min(len);
    let start = off.max(head);
    if start < end && f.read_exact_at(&mut buf[start..end], start as u64).is_err() {
        return None;
    }
    let Ok(pe) = Pe::parse(&buf) else {
        return None;
    };
    let Ok(Some(ex)) = vmmate_pe::exports::Exports::new(&pe) else {
        return None;
    };
    [&b"IsSandboxedProcess"[..], b"GetHandleVerifier"]
        .iter()
        .all(|n| matches!(ex.by_name(n, None), Ok(Some(_))))
        .then_some(m)
}

/// What one planner pass produced, detached from the borrowed images.
enum Pass {
    NeedMore(Vec<String>),
    Done(Box<Report>),
}

/// Whether the exe's manifest (embedded resource or `<exe>.manifest`) depends on Common
/// Controls v6: Windows and Wine then load comctl32 from WinSxS, not System32.
fn wants_comctl32_v6(exe: &Path, pe: &Pe<'_>) -> bool {
    const NEEDLE: &[u8] = b"microsoft.windows.common-controls";
    let has = |b: &[u8]| {
        b.iter().enumerate().any(|(i, &c)| {
            c | 0x20 == b'm'
                && b.get(i..i + NEEDLE.len())
                    .is_some_and(|w| w.eq_ignore_ascii_case(NEEDLE))
        })
    };
    // Only the resource directory can hold an embedded manifest.
    let rsrc = pe
        .dir(2)
        .and_then(|d| pe.bytes_at(d.rva, d.size as usize, "resources").ok());
    let mut side = exe.as_os_str().to_owned();
    side.push(".manifest");
    rsrc.is_some_and(has)
        || crate::policy::read_guest_file(Path::new(&side), 1 << 20).is_ok_and(|m| has(&m))
}

/// `winsxs/<arch>_microsoft.windows.common-controls_6595b64144ccf1df_6.*/comctl32.dll`.
fn comctl32_v6(winsxs: &Path, machine: u16) -> Option<PathBuf> {
    let prefix = if machine == machine::I386 {
        "x86_"
    } else {
        "amd64_"
    };
    let mut hits: Vec<PathBuf> = std::fs::read_dir(winsxs)
        .ok()?
        .flatten()
        // real folders and files only (the entry's own type, an lstat): the guest's links are
        // never followed, and one to a protected folder would make macOS ask for access
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            let n = n.to_ascii_lowercase();
            n.starts_with(prefix)
                && n.contains("microsoft.windows.common-controls_6595b64144ccf1df_6.")
        })
        .map(|n| winsxs.join(n).join("comctl32.dll"))
        .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
        .collect();
    hits.sort();
    hits.pop()
}

/// The engine's API-set schema, read at run time from its schema DLL in System32/SysWOW64, then
/// in the engine's builtins (never compiled in: the schema is the engine's data). The exe's own
/// folder is not searched (the loader never takes the schema from there). An engine without a
/// readable one is an `engine_missing` error naming every place tried.
fn engine_schema(dirs: &[SearchDir]) -> Result<ApiSetMap> {
    let mut tried = Vec::new();
    for d in dirs.iter().filter(|d| d.label != "app") {
        let p = d.path.join(vmmate_pe::apiset::SCHEMA_DLL);
        let why = match crate::policy::read_guest_file(&p, MAX_SCHEMA) {
            Ok(b) => match ApiSetMap::from_schema_dll(&b) {
                Ok(m) => return Ok(m),
                Err(e) => e.to_string(),
            },
            Err(e) => e.to_string(),
        };
        tried.push(format!("{} ({why})", p.display()));
    }
    Err(Error::EngineMissing(format!(
        "no readable API-set schema ({}) in the environment or the engine, so api-ms-win-* imports cannot be resolved; tried: {}. Reinstall the engine or rebuild the environment from its base.",
        vmmate_pe::apiset::SCHEMA_DLL,
        if tried.is_empty() {
            "no system or builtin directory".to_string()
        } else {
            tried.join("; ")
        }
    )))
}

/// Check `exe` (host path) against `dirs` (from [`search_dirs`]); `winsxs` is the prefix's
/// side-by-side store, for manifests that ask for comctl32 v6.
pub fn check(exe: &Path, dirs: Vec<SearchDir>, winsxs: Option<&Path>) -> Result<Report> {
    let t0 = Instant::now();
    // Installers carry their payload as an overlay after the sections: never read.
    let (exe_bytes, exe_read) = read_image(exe, true)?;
    let pe = Pe::parse(&exe_bytes)
        .map_err(|e| Error::InvalidArgument(format!("{} is not a PE image: {e}", exe.display())))?;
    let exe_name = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| "app.exe".into());
    let apiset = engine_schema(&dirs)?;
    let mut store = Store::new(dirs, pe.machine);
    if let Some(v6) = winsxs
        .filter(|_| wants_comctl32_v6(exe, &pe))
        .and_then(|w| comctl32_v6(w, pe.machine))
    {
        store.redirect.insert("comctl32.dll".into(), v6);
    }
    store.bytes = exe_read;
    store.nfiles = 1;
    // The exe's own imports (and delay imports) seed the closure; ntdll and kernel32 always load.
    let mut roots = vec!["ntdll.dll".to_string(), "kernel32.dll".to_string()];
    for i in Imports::new(&pe)
        .flatten()
        .chain(DelayImports::new(&pe).flatten())
    {
        if let Some(n) = normalize(i.dll) {
            match apiset.resolve(n.as_bytes(), exe_name.as_bytes()) {
                ApiSet::NotApiSet => roots.push(n),
                ApiSet::Target(t) => roots.push(String::from_utf8_lossy(t).into()),
                _ => {}
            }
        }
    }
    store.read_closure(&roots, &apiset);
    let delay_names: Vec<String> = DelayImports::new(&pe)
        .flatten()
        .map(|d| String::from_utf8_lossy(d.dll).into_owned())
        .collect();
    let mut passes = 0;
    loop {
        passes += 1;
        match plan_pass(&store, &apiset, &exe_name, &exe_bytes, &delay_names, passes) {
            Pass::NeedMore(names) if passes < MAX_PASSES => {
                store.read_closure(&names, &apiset);
            }
            Pass::NeedMore(_) => unreachable!("plan_pass returns Done on the last pass"),
            Pass::Done(mut r) => {
                r.files_read = store.nfiles;
                r.bytes_read = store.bytes;
                r.planner_passes = passes;
                r.us = t0.elapsed().as_micros() as u64;
                return Ok(*r);
            }
        }
    }
}

fn plan_pass(
    store: &Store,
    apiset: &ApiSetMap,
    exe_name: &str,
    exe_bytes: &[u8],
    delay_names: &[String],
    pass: usize,
) -> Pass {
    // The engine's plain ARM64 DLLs an x86-64 process maps (arm64_only_for_x64), as the planner
    // binds them: relabelled x86-64.
    let arm64_only: Vec<BTreeMap<&str, Vec<u8>>> = store
        .dirs
        .iter()
        .zip(&store.files)
        .map(|(sd, files)| {
            files
                .iter()
                .filter(|(_, b)| {
                    Pe::parse(b).is_ok_and(|p| arm64_only_for_x64(&p, store.machine, sd.label))
                })
                .map(|(n, b)| (n.as_str(), with_machine(b, machine::AMD64)))
                .collect()
        })
        .collect();
    let dirs: Vec<Dir<'_>> = store
        .dirs
        .iter()
        .zip(&store.files)
        .zip(&arm64_only)
        .map(|((sd, files), relabelled)| {
            let mut d = Dir::new(sd.label);
            for (n, b) in files {
                d.insert(n, relabelled.get(n.as_str()).map_or(&b[..], |v| &v[..]));
            }
            d
        })
        .collect();
    let cfg = Config {
        dirs: &dirs,
        search: (0..dirs.len()).collect(),
        system: 1,
        known_dlls: KNOWN_DLLS
            .iter()
            .map(|k| k.as_bytes().to_vec().into_boxed_slice())
            .collect(),
        apiset,
        limits: Limits::default(),
    };
    let mut p = Planner::new(&cfg);
    let init = p.process_init(exe_name, exe_bytes, "ntdll.dll", &["kernel32.dll"]);
    let static_diags = p.diags.len();
    let static_failed = p.failed;
    // Delay-loaded DLLs load at first call through LdrLoadDll: plan each like a LoadLibrary.
    let mut delay_ranges = Vec::new();
    if init.is_ok() {
        for n in delay_names {
            let start = p.diags.len();
            p.load_library(n);
            delay_ranges.push((n.clone(), start, p.diags.len()));
        }
    }
    // Forwarder targets (and their closures) not read yet: read them and plan again.
    let unread: Vec<String> = p
        .diags
        .iter()
        .filter_map(|d| match d {
            Diagnostic::MissingDll { name, .. } if !store.probed.contains(&**name) => {
                Some(name.to_string())
            }
            _ => None,
        })
        .collect();
    if !unread.is_empty() && pass < MAX_PASSES {
        return Pass::NeedMore(unread);
    }
    let mut r = Report {
        machine: machine_name(Pe::parse(exe_bytes).map(|p| p.machine).unwrap_or(0)),
        loadable: init.is_ok() && !static_failed,
        modules: Vec::new(),
        gaps: Vec::new(),
        summary: Summary::default(),
        files_read: 0,
        bytes_read: 0,
        planner_passes: pass,
        redirects: store
            .redirect
            .iter()
            .map(|(n, p)| format!("{n} -> {}", p.display()))
            .collect(),
        us: 0,
    };
    if let Err(e) = init {
        push(
            &mut r.gaps,
            GapKind::BadExecutable,
            exe_name.to_string(),
            format!("planning the process start failed: {e} (ntdll/kernel32 or the exe itself)"),
        );
        return Pass::Done(Box::new(r));
    }
    let label = |m: &vmmate_pe::plan::Module<'_>| -> &'static str {
        if m.dir == usize::MAX {
            "exe"
        } else {
            store.dirs.get(m.dir).map_or("?", |d| d.label)
        }
    };
    let is_app =
        |id: ModuleId| p.modules[id as usize].dir == usize::MAX || p.modules[id as usize].dir == 0;
    let name = |id: ModuleId| p.modules[id as usize].name.to_string();
    for m in &p.modules {
        r.modules.push(ModuleInfo {
            name: m.name.to_string(),
            from: label(m),
            imports_bound: m.bound_symbols,
            imports_missing: m.missing_symbols,
        });
        if m.dir == usize::MAX || m.dir == 0 {
            r.summary.missing_symbols_in_app += m.missing_symbols;
        } else {
            r.summary.missing_symbols_in_system += m.missing_symbols;
        }
    }
    for (id, m) in p.modules.iter().enumerate() {
        if !arm64_only
            .get(m.dir)
            .is_some_and(|d| d.contains_key(&*m.name))
        {
            continue;
        }
        r.summary.arm64_only_dlls += 1;
        let importers: Vec<String> = p
            .modules
            .iter()
            .filter(|i| i.deps.contains(&(id as ModuleId)))
            .map(|i| i.name.to_string())
            .collect();
        push(
            &mut r.gaps,
            GapKind::Arm64OnlyDll,
            m.name.to_string(),
            format!(
                "{} ({}) is a plain arm64 build: loadable, not callable from x64. The engine maps it into this x86_64 process, so it starts; x86-64 code that calls into it (imported by {}) may crash",
                m.name,
                label(m),
                if importers.is_empty() {
                    "none".to_string()
                } else {
                    importers.join(", ")
                }
            ),
        );
    }
    let in_delay = |i: usize| delay_ranges.iter().find(|(_, s, e)| i >= *s && i < *e);
    for (i, d) in p.diags.iter().enumerate() {
        let delay = if i >= static_diags { in_delay(i) } else { None };
        match d {
            Diagnostic::MissingDll {
                importer,
                name: dll,
            } => {
                if let Some((root, _, _)) = delay {
                    r.summary.missing_delay_dlls += 1;
                    let via = if root.eq_ignore_ascii_case(dll) {
                        String::new()
                    } else {
                        format!(
                            " (needed by delay-loaded {root}, imported by {})",
                            name(*importer)
                        )
                    };
                    push(
                        &mut r.gaps,
                        GapKind::MissingDelayDll,
                        dll.to_string(),
                        format!(
                            "{dll}{via} is delay-loaded by the app and not found on the search path ({}); the first call into it fails",
                            search_list(store)
                        ),
                    );
                } else {
                    r.summary.missing_dlls += 1;
                    push(
                        &mut r.gaps,
                        GapKind::MissingDll,
                        dll.to_string(),
                        format!(
                            "{} imports {dll}: not found on the search path ({}); the process cannot start",
                            name(*importer),
                            search_list(store)
                        ),
                    );
                }
            }
            Diagnostic::MissingSymbol {
                importer,
                dll,
                symbol,
            } if is_app(*importer) => push(
                &mut r.gaps,
                GapKind::MissingImport,
                format!("{}!{symbol}", name(*dll)),
                format!(
                    "{} imports {symbol} from {}, which does not export it: Wine binds a stub that fails when called (Windows would refuse to load)",
                    name(*importer),
                    name(*dll)
                ),
            ),
            Diagnostic::MissingSymbol { .. } => {}
            Diagnostic::WrongMachine {
                name: dll,
                machine: m,
            } => {
                r.summary.wrong_arch_dlls += 1;
                push(
                    &mut r.gaps,
                    GapKind::WrongArchDll,
                    dll.to_string(),
                    format!(
                        "a {} build of {dll} is on the search path of this {} app; the loader skips it and keeps searching",
                        machine_name(*m),
                        r.machine
                    ),
                );
            }
            Diagnostic::ApiSetUnresolved {
                importer,
                name: set,
            } => {
                r.summary.apiset_unresolved += 1;
                push(
                    &mut r.gaps,
                    GapKind::ApisetUnresolved,
                    set.to_string(),
                    format!(
                        "{} imports API set {set}, which has no host DLL in this engine's schema",
                        name(*importer)
                    ),
                );
            }
            Diagnostic::ImportCycle { from, to } if is_app(*from) || is_app(*to) => {
                r.summary.app_import_cycles += 1;
                push(
                    &mut r.gaps,
                    GapKind::ImportCycle,
                    format!("{} <-> {}", name(*from), name(*to)),
                    format!(
                        "{} and {} import each other: one DllMain runs before its dependency is initialised (the loader breaks the cycle at {})",
                        name(*from),
                        name(*to),
                        name(*to)
                    ),
                );
            }
            Diagnostic::ImportCycle { .. } => {}
            Diagnostic::BadImage { name: n, error } => {
                r.summary.bad_images += 1;
                push(
                    &mut r.gaps,
                    GapKind::BadExecutable,
                    n.to_string(),
                    format!("{n}: not a loadable PE image: {error}"),
                );
            }
            Diagnostic::BadTable { error, .. } if is_delay_table_error(error) => {
                r.summary.unreadable_delay_tables += 1;
            }
            Diagnostic::BadTable { module, error } if is_app(*module) => {
                r.summary.bad_images += 1;
                push(
                    &mut r.gaps,
                    GapKind::BadExecutable,
                    name(*module),
                    format!("{}: malformed table: {error}", name(*module)),
                );
            }
            Diagnostic::BadName { importer, name: n } if is_app(*importer) => push(
                &mut r.gaps,
                GapKind::BadExecutable,
                n.to_string(),
                format!("{} imports an invalid DLL name {n:?}", name(*importer)),
            ),
            Diagnostic::BadTable { .. } | Diagnostic::BadName { .. } => {}
            Diagnostic::ForwardTooDeep { importer, dll } if is_app(*importer) => push(
                &mut r.gaps,
                GapKind::MissingImport,
                name(*dll),
                format!(
                    "{} imports from {} through a forwarder chain longer than 16",
                    name(*importer),
                    name(*dll)
                ),
            ),
            Diagnostic::ForwardTooDeep { .. } => {}
            Diagnostic::TooManyModules => push(
                &mut r.gaps,
                GapKind::BadExecutable,
                "modules".into(),
                "the import closure exceeds 4096 modules".into(),
            ),
        }
    }
    Pass::Done(Box::new(r))
}

/// A failure to read a delay-import descriptor or its strings (not a loader table).
fn is_delay_table_error(e: &vmmate_pe::Error) -> bool {
    use vmmate_pe::Error as E;
    let what = match e {
        E::Truncated(w) | E::BadMagic(w) | E::Malformed(w) | E::Limit(w) | E::Unsupported(w) => w,
        E::BadRva { what, .. } => what,
    };
    what.starts_with("delay")
}

fn search_list(store: &Store) -> String {
    store
        .dirs
        .iter()
        .map(|d| d.label)
        .collect::<Vec<_>>()
        .join(", ")
}

fn push(gaps: &mut Vec<Gap>, kind: GapKind, subject: String, evidence: String) {
    if gaps.iter().any(|g| g.kind == kind && g.subject == subject) {
        return;
    }
    let next_steps = steps(&kind);
    gaps.push(Gap {
        kind,
        subject,
        evidence,
        next_steps,
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An ARM64X hybrid serves x86-64 processes (its ARM64EC view), a plain arm64 image does
    /// not. The hybrid is a real one named by VMMATE_ARM64X_SAMPLE (Office's
    /// AppvIsvSubsystems64.dll, not redistributable): `cargo test -p vmmate arm64x_serves --
    /// --ignored`.
    #[test]
    #[ignore = "needs VMMATE_ARM64X_SAMPLE"]
    fn arm64x_serves_x64_processes() {
        let p = std::env::var("VMMATE_ARM64X_SAMPLE").expect("VMMATE_ARM64X_SAMPLE");
        let b = std::fs::read(p).unwrap();
        let pe = Pe::parse(&b).unwrap();
        assert_eq!(pe.machine, machine::ARM64);
        assert!(view_for(&pe, machine::AMD64).is_some());
        assert!(view_for(&pe, machine::ARM64).is_some());
        assert!(view_for(&pe, machine::I386).is_none());
        let plain = pe_exporting(machine::ARM64, &["F"]);
        assert!(view_for(&Pe::parse(&plain).unwrap(), machine::AMD64).is_none());
    }

    /// A hand-built PE32+ exe for `machine` with one section (RVA 0x1000, raw 0x200) holding an
    /// export directory that names `names` (sorted by the caller), each an address in the section
    /// past the directory.
    pub(crate) fn pe_exporting(machine: u16, names: &[&str]) -> Vec<u8> {
        let n = names.len() as u32;
        let (funcs, nametab, ords) = (0x1028u32, 0x1028 + 4 * n, 0x1028 + 8 * n);
        let mut strings = Vec::new();
        let mut name_rvas = Vec::new();
        let str0 = ords + 2 * n;
        for nm in names {
            name_rvas.push(str0 + strings.len() as u32);
            strings.extend_from_slice(nm.as_bytes());
            strings.push(0);
        }
        let dir_size = str0 + strings.len() as u32 - 0x1000;
        let mut body = vec![0u8; 0x1000];
        let w32 = |b: &mut Vec<u8>, rva: u32, x: u32| {
            let o = (rva - 0x1000) as usize;
            b[o..o + 4].copy_from_slice(&x.to_le_bytes())
        };
        w32(&mut body, 0x1000 + 16, 1); // ordinal base
        w32(&mut body, 0x1000 + 20, n);
        w32(&mut body, 0x1000 + 24, n);
        w32(&mut body, 0x1000 + 28, funcs);
        w32(&mut body, 0x1000 + 32, nametab);
        w32(&mut body, 0x1000 + 36, ords);
        for i in 0..n {
            w32(&mut body, funcs + 4 * i, 0x1800 + 4 * i);
            w32(&mut body, nametab + 4 * i, name_rvas[i as usize]);
            let o = (ords + 2 * i - 0x1000) as usize;
            body[o..o + 2].copy_from_slice(&(i as u16).to_le_bytes());
        }
        let o = (str0 - 0x1000) as usize;
        body[o..o + strings.len()].copy_from_slice(&strings);
        let (lfanew, opt) = (0x40usize, 112 + 16 * 8);
        let st = lfanew + 24 + opt;
        let mut v = vec![0u8; 0x200 + body.len()];
        let p16 = |v: &mut Vec<u8>, o: usize, x: u16| v[o..o + 2].copy_from_slice(&x.to_le_bytes());
        let p32 = |v: &mut Vec<u8>, o: usize, x: u32| v[o..o + 4].copy_from_slice(&x.to_le_bytes());
        v[..2].copy_from_slice(b"MZ");
        p32(&mut v, 0x3c, lfanew as u32);
        v[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
        let fh = lfanew + 4;
        p16(&mut v, fh, machine);
        p16(&mut v, fh + 2, 1);
        p16(&mut v, fh + 16, opt as u16);
        p16(&mut v, fh + 18, 0x22);
        let o = fh + 20;
        p16(&mut v, o, 0x20b);
        v[o + 24..o + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
        p32(&mut v, o + 32, 0x1000);
        p32(&mut v, o + 36, 0x200);
        p32(&mut v, o + 56, 0x2000);
        p32(&mut v, o + 60, 0x200);
        p32(&mut v, o + 108, 16);
        if n > 0 {
            p32(&mut v, o + 112, 0x1000);
            p32(&mut v, o + 116, dir_size);
        }
        v[st..st + 6].copy_from_slice(b".rdata");
        p32(&mut v, st + 8, body.len() as u32);
        p32(&mut v, st + 12, 0x1000);
        p32(&mut v, st + 16, body.len() as u32);
        p32(&mut v, st + 20, 0x200);
        p32(&mut v, st + 36, 0x4000_0040);
        v[0x200..].copy_from_slice(&body);
        v
    }

    #[test]
    fn arm64_chromium_brokers_are_recognised_by_their_two_exports() {
        let dir = std::env::temp_dir().join(format!("vmm-chromium-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let both = ["GetHandleVerifier", "IsSandboxedProcess"];
        let cases: [(&str, u16, &[&str], bool); 5] = [
            ("arm64", machine::ARM64, &both, true),
            (
                "arm64-more",
                machine::ARM64,
                &[
                    "Cr_z_crc32",
                    "GetHandleVerifier",
                    "IsSandboxedProcess",
                    "uv_walk",
                ],
                true,
            ),
            ("x64", 0x8664, &both, false),
            ("one", machine::ARM64, &["IsSandboxedProcess"], false),
            ("none", machine::ARM64, &[], false),
        ];
        for (tag, m, names, want) in cases {
            let p = dir.join(format!("{tag}.exe"));
            std::fs::write(&p, pe_exporting(m, names)).unwrap();
            let f = std::fs::File::open(&p).unwrap();
            assert_eq!(arm64_chromium_broker(&f), want, "{tag}");
            // any machine: the x64 broker too, never a program without both exports
            assert_eq!(chromium_broker(&f), want || tag == "x64", "{tag}");
        }
        // not a PE, truncated, a directory: false, never a panic
        let junk = dir.join("junk.exe");
        std::fs::write(&junk, b"MZ not really").unwrap();
        assert!(!arm64_chromium_broker(&std::fs::File::open(&junk).unwrap()));
        let mut cut = pe_exporting(machine::ARM64, &both);
        cut.truncate(0x1f0); // headers only: the export directory is past the end
        std::fs::write(&junk, &cut).unwrap();
        assert!(!arm64_chromium_broker(&std::fs::File::open(&junk).unwrap()));
        assert!(!arm64_chromium_broker(&std::fs::File::open(&dir).unwrap()));
        assert!(!chromium_broker(&std::fs::File::open(&dir).unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_delay_tables_are_not_gaps() {
        use vmmate_pe::Error as E;
        assert!(is_delay_table_error(&E::BadRva {
            what: "delay descriptor",
            rva: 0x1f130
        }));
        assert!(is_delay_table_error(&E::Limit("delay import descriptors")));
        assert!(!is_delay_table_error(&E::BadRva {
            what: "import descriptor",
            rva: 1
        }));
        assert!(!is_delay_table_error(&E::Limit("export name")));
    }

    #[test]
    fn names_normalise_like_the_loader() {
        assert_eq!(normalize(b"KERNEL32").as_deref(), Some("kernel32.dll"));
        assert_eq!(normalize(b"Foo.DLL  ").as_deref(), Some("foo.dll"));
        assert_eq!(normalize(b"x.drv").as_deref(), Some("x.drv"));
        assert_eq!(normalize(b"c:\\x.dll"), None);
        assert_eq!(normalize(b""), None);
    }

    #[test]
    fn search_dirs_pick_syswow64_for_32_bit_exes_in_64_bit_prefixes() {
        let env = Path::new("/e");
        let exe = Path::new("/e/drive_c/apps/x/a.exe");
        let d = search_dirs(env, exe, machine::I386, "win64", None);
        assert_eq!(d[0].path, Path::new("/e/drive_c/apps/x"));
        assert_eq!(d[1].label, "syswow64");
        let d = search_dirs(env, exe, machine::I386, "win32", Some("/b".into()));
        assert_eq!(d[1].label, "system32");
        assert_eq!(d[2].label, "builtin");
        let d = search_dirs(env, exe, machine::AMD64, "win64", None);
        assert_eq!(d[1].path, Path::new("/e/drive_c/windows/system32"));
    }

    #[test]
    fn not_a_pe_is_an_invalid_argument() {
        let d = std::env::temp_dir().join(format!("vmm-ic-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("a.exe");
        std::fs::write(&f, b"MZ nope").unwrap();
        let e = check(&f, vec![], None).unwrap_err();
        assert_eq!(e.kind(), "invalid_argument");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The schema comes from the environment or the engine at run time: without one the check
    /// is an engine_missing error naming the places it tried; the exe's own folder never counts;
    /// a synthetic schema DLL in System32 is read and used.
    #[test]
    fn the_api_set_schema_is_read_from_the_engine_at_run_time() {
        let root = std::env::temp_dir().join(format!("vmm-ic-schema-{}", crate::env::new_id()));
        let app = root.join("drive_c/apps/t");
        let sys = root.join("drive_c/windows/system32");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&sys).unwrap();
        let exe = app.join("a.exe");
        std::fs::write(&exe, pe_exporting(machine::AMD64, &["f"])).unwrap();
        let schema = ApiSetMap::parse("api-ms-win-core-synch-l1-2-0 = kernelbase.dll\n").unwrap();
        std::fs::write(
            app.join(vmmate_pe::apiset::SCHEMA_DLL),
            schema.to_schema_dll(true),
        )
        .unwrap();
        let dirs = search_dirs(&root, &exe, machine::AMD64, "win64", None);
        let e = check(&exe, dirs.clone(), None).unwrap_err();
        assert_eq!(e.kind(), "engine_missing");
        let msg = e.to_string();
        assert!(
            msg.contains("apisetschema.dll") && msg.contains("system32"),
            "{msg}"
        );
        assert!(engine_schema(&dirs).is_err());
        std::fs::write(sys.join(vmmate_pe::apiset::SCHEMA_DLL), b"MZ not a schema").unwrap();
        assert!(
            engine_schema(&dirs)
                .unwrap_err()
                .to_string()
                .contains("system32")
        );
        std::fs::write(
            sys.join(vmmate_pe::apiset::SCHEMA_DLL),
            schema.to_schema_dll(true),
        )
        .unwrap();
        let m = engine_schema(&dirs).unwrap();
        assert_eq!(
            m.resolve(b"api-ms-win-core-synch-l1-2-0.dll", b"a.exe"),
            ApiSet::Target(b"kernelbase.dll")
        );
        assert!(check(&exe, dirs, None).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- fixtures: tiny PEs built with mingw-w64 at test time (skipped without it) ----

    const DLLMAIN: &str = "int __stdcall DllMain(void *h, unsigned r, void *p) { (void)h; (void)r; (void)p; return 1; }\n";

    #[allow(
        clippy::disallowed_methods,
        reason = "the test toolchain, not an engine process"
    )]
    fn tool(cmd: &str, args: &[&str], cwd: &Path) -> bool {
        std::process::Command::new(cmd)
            .args(args)
            .current_dir(cwd)
            .output()
            .is_ok_and(|o| {
                if !o.status.success() {
                    eprintln!("{cmd} {args:?}: {}", String::from_utf8_lossy(&o.stderr));
                }
                o.status.success()
            })
    }

    /// One DLL: `name.c` + `name.def`, linked against import libs in `cwd`.
    fn dll(arch: &str, cwd: &Path, name: &str, src: &str, def: &str, libs: &[&str]) {
        std::fs::write(cwd.join(format!("{name}.c")), format!("{src}{DLLMAIN}")).unwrap();
        std::fs::write(cwd.join(format!("{name}.def")), def).unwrap();
        let entry = if arch == "i686" {
            "_DllMain@12"
        } else {
            "DllMain"
        };
        let (c, d, o, e) = (
            format!("{name}.c"),
            format!("{name}.def"),
            format!("{name}.dll"),
            format!("-Wl,--entry,{entry}"),
        );
        let mut args = vec!["-O1", "-shared", "-nostdlib", "-o", &o, &c, &d, &e, "-L."];
        args.extend_from_slice(libs);
        assert!(tool(&format!("{arch}-w64-mingw32-gcc"), &args, cwd));
    }

    fn implib(arch: &str, cwd: &Path, dll: &str, def: &str, delay: bool) {
        let stem = dll.trim_end_matches(".dll");
        let (d, l) = (format!("{stem}.idef"), format!("lib{stem}.a"));
        std::fs::write(cwd.join(&d), def).unwrap();
        let kind = if delay {
            "--output-delaylib"
        } else {
            "--output-lib"
        };
        let a = ["--input-def", &d, "--dllname", dll, kind, &l];
        assert!(tool(&format!("{arch}-w64-mingw32-dlltool"), &a, cwd));
    }

    /// An environment-shaped tree: `drive_c/windows/system32/{ntdll,kernel32}.dll` and
    /// `drive_c/apps/t/{app.exe, present.dll, cyc1.dll, cyc2.dll, wrongarch.dll (i686)}`.
    /// app.exe imports k_func + k_gone (not exported) from kernel32, present.dll, gone.dll
    /// (absent), wrongarch.dll (only an i686 build), cyc1.dll (cyc1 <-> cyc2), an API set
    /// with no host, and delay-imports lazy.dll (absent).
    pub(crate) fn fixture_env(tag: &str) -> Option<PathBuf> {
        if !tool("x86_64-w64-mingw32-gcc", &["--version"], Path::new("/"))
            || !tool("i686-w64-mingw32-gcc", &["--version"], Path::new("/"))
        {
            eprintln!("SKIP: mingw-w64 not installed");
            return None;
        }
        let root = std::env::temp_dir().join(format!("vmm-ic-{tag}-{}", crate::env::new_id()));
        let b = root.join("build");
        let b32 = root.join("build32");
        std::fs::create_dir_all(&b).unwrap();
        std::fs::create_dir_all(&b32).unwrap();
        let a = "x86_64";
        implib(
            a,
            &b,
            "ntdll.dll",
            "LIBRARY ntdll.dll\nEXPORTS\nnt_func\n",
            false,
        );
        dll(
            a,
            &b,
            "ntdll",
            "int nt_func(void) { return 1; }\n",
            "LIBRARY ntdll.dll\nEXPORTS\nnt_func\n",
            &[],
        );
        dll(
            a,
            &b,
            "kernel32",
            "int nt_func(void);\nint k_func(void) { return nt_func(); }\n",
            "LIBRARY kernel32.dll\nEXPORTS\nk_func\n",
            &["-lntdll"],
        );
        implib(
            a,
            &b,
            "kernel32.dll",
            "LIBRARY kernel32.dll\nEXPORTS\nk_func\nk_gone\n",
            false,
        );
        dll(
            a,
            &b,
            "present",
            "int p_func(void) { return 2; }\n",
            "LIBRARY present.dll\nEXPORTS\np_func\n",
            &[],
        );
        implib(
            a,
            &b,
            "present.dll",
            "LIBRARY present.dll\nEXPORTS\np_func\n",
            false,
        );
        implib(
            a,
            &b,
            "gone.dll",
            "LIBRARY gone.dll\nEXPORTS\ng_func\n",
            false,
        );
        implib(
            a,
            &b,
            "wrongarch.dll",
            "LIBRARY wrongarch.dll\nEXPORTS\nw_func\n",
            false,
        );
        implib(a, &b, "cyc1.dll", "LIBRARY cyc1.dll\nEXPORTS\nc1\n", false);
        implib(a, &b, "cyc2.dll", "LIBRARY cyc2.dll\nEXPORTS\nc2\n", false);
        implib(
            a,
            &b,
            "api-ms-win-vmmate-test-l1-1-0.dll",
            "LIBRARY api-ms-win-vmmate-test-l1-1-0.dll\nEXPORTS\na_func\n",
            false,
        );
        implib(
            a,
            &b,
            "lazy.dll",
            "LIBRARY lazy.dll\nEXPORTS\nl_func\n",
            true,
        );
        dll(
            a,
            &b,
            "cyc1",
            "int c2(void);\nint c1(void) { return 1; }\nint c1b(void) { return c2(); }\n",
            "LIBRARY cyc1.dll\nEXPORTS\nc1\nc1b\n",
            &["-lcyc2"],
        );
        dll(
            a,
            &b,
            "cyc2",
            "int c1(void);\nint c2(void) { return c1(); }\n",
            "LIBRARY cyc2.dll\nEXPORTS\nc2\n",
            &["-lcyc1"],
        );
        dll(
            "i686",
            &b32,
            "wrongarch",
            "int w_func(void) { return 3; }\n",
            "LIBRARY wrongarch.dll\nEXPORTS\nw_func\n",
            &[],
        );
        let exe_c = "int k_func(void); int k_gone(void); int p_func(void); int g_func(void);\n\
                     int w_func(void); int c1(void); int a_func(void); int l_func(void);\n\
                     void *__delayLoadHelper2(void *d, void **s) { (void)d; return *s; }\n\
                     int start(void) { return k_func() + k_gone() + p_func() + g_func() + w_func() + c1() + a_func() + l_func(); }\n";
        std::fs::write(b.join("app.c"), exe_c).unwrap();
        let libs = [
            "-lkernel32",
            "-lpresent",
            "-lgone",
            "-lwrongarch",
            "-lcyc1",
            "-lapi-ms-win-vmmate-test-l1-1-0",
            "-llazy",
        ];
        let mut args = vec![
            "-O1",
            "-nostdlib",
            "-o",
            "app.exe",
            "app.c",
            "-Wl,--entry,start",
            "-L.",
        ];
        args.extend_from_slice(&libs);
        assert!(tool("x86_64-w64-mingw32-gcc", &args, &b));
        let sys = root.join("drive_c/windows/system32");
        let app = root.join("drive_c/apps/t");
        std::fs::create_dir_all(&sys).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        for f in ["ntdll.dll", "kernel32.dll"] {
            std::fs::copy(b.join(f), sys.join(f)).unwrap();
        }
        // the engine's API-set schema DLL, synthetic: the app's test set is not in it
        let schema = ApiSetMap::parse("api-ms-win-core-synch-l1-2-0 = kernelbase.dll\n").unwrap();
        std::fs::write(
            sys.join(vmmate_pe::apiset::SCHEMA_DLL),
            schema.to_schema_dll(true),
        )
        .unwrap();
        for f in ["app.exe", "present.dll", "cyc1.dll", "cyc2.dll"] {
            std::fs::copy(b.join(f), app.join(f)).unwrap();
        }
        std::fs::copy(b32.join("wrongarch.dll"), app.join("wrongarch.dll")).unwrap();
        Some(root)
    }

    fn kinds(r: &Report) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = r
            .gaps
            .iter()
            .map(|g| {
                let k = serde_json::to_value(&g.kind).unwrap();
                (k.as_str().unwrap().to_string(), g.subject.clone())
            })
            .collect();
        v.sort();
        v
    }

    /// An x86-64 program loads ARM64X hybrids (the arm64 engines' system DLLs, the VC++
    /// redistributable's vcruntime140/msvcp140 there) through their ARM64EC view; an arm64 one
    /// loads them as they are; an i386 one skips them (skipped when no arm64 engine is there).
    #[test]
    fn x64_programs_load_arm64x_hybrids_through_their_ec_view() {
        let Some(h) = std::env::var_os("HOME") else {
            return;
        };
        let Ok(b) = std::fs::read(std::path::PathBuf::from(h).join(
            ".vmmate/engines/wine-arm64x-wow-ref1/Wine.app/Contents/Resources/wine/lib/wine/aarch64-windows/kernel32.dll",
        )) else {
            return;
        };
        let pe = Pe::parse(&b).unwrap();
        assert_eq!(
            view_for(&pe, machine::AMD64).map(|v| v.machine),
            Some(machine::AMD64)
        );
        assert_eq!(
            view_for(&pe, machine::ARM64).map(|v| v.machine),
            Some(machine::ARM64)
        );
        assert!(view_for(&pe, machine::I386).is_none());
        // a plain ARM64 image is not loadable by x86-64
        let plain = pe_exporting(machine::ARM64, &["f"]);
        assert!(view_for(&Pe::parse(&plain).unwrap(), machine::AMD64).is_none());
    }

    /// The engine's plain ARM64 DLL (no ARM64EC view; ref1's usp10.dll) in System32,
    /// imported by an x86-64 DLL (Inkscape's libharfbuzz-0.dll): the engine maps it, so the
    /// app is loadable, with one arm64_only_dll warning and no missing or wrong-arch gap. The
    /// same image in the app's own folder stays a wrong-architecture DLL the loader skips.
    #[test]
    fn x64_programs_map_the_engines_plain_arm64_dlls_as_a_warning() {
        if !tool("x86_64-w64-mingw32-gcc", &["--version"], Path::new("/")) {
            eprintln!("SKIP: mingw-w64 not installed");
            return;
        }
        let root = std::env::temp_dir().join(format!("vmm-ic-arm64only-{}", crate::env::new_id()));
        let b = root.join("build");
        std::fs::create_dir_all(&b).unwrap();
        let a = "x86_64";
        implib(
            a,
            &b,
            "ntdll.dll",
            "LIBRARY ntdll.dll\nEXPORTS\nnt_func\n",
            false,
        );
        dll(
            a,
            &b,
            "ntdll",
            "int nt_func(void) { return 1; }\n",
            "LIBRARY ntdll.dll\nEXPORTS\nnt_func\n",
            &[],
        );
        dll(
            a,
            &b,
            "kernel32",
            "int nt_func(void);\nint k_func(void) { return nt_func(); }\n",
            "LIBRARY kernel32.dll\nEXPORTS\nk_func\n",
            &["-lntdll"],
        );
        implib(
            a,
            &b,
            "kernel32.dll",
            "LIBRARY kernel32.dll\nEXPORTS\nk_func\n",
            false,
        );
        implib(
            a,
            &b,
            "usp10.dll",
            "LIBRARY usp10.dll\nEXPORTS\nScriptItemize\n",
            false,
        );
        dll(
            a,
            &b,
            "harf",
            "int ScriptItemize(void);\nint h_func(void) { return ScriptItemize(); }\n",
            "LIBRARY harf.dll\nEXPORTS\nh_func\n",
            &["-lusp10"],
        );
        implib(
            a,
            &b,
            "harf.dll",
            "LIBRARY harf.dll\nEXPORTS\nh_func\n",
            false,
        );
        std::fs::write(
            b.join("app.c"),
            "int k_func(void); int h_func(void);\nint start(void) { return k_func() + h_func(); }\n",
        )
        .unwrap();
        let args = [
            "-O1",
            "-nostdlib",
            "-o",
            "app.exe",
            "app.c",
            "-Wl,--entry,start",
            "-L.",
            "-lkernel32",
            "-lharf",
        ];
        assert!(tool("x86_64-w64-mingw32-gcc", &args, &b));
        let sys = root.join("drive_c/windows/system32");
        let app = root.join("drive_c/apps/t");
        std::fs::create_dir_all(&sys).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        for f in ["ntdll.dll", "kernel32.dll"] {
            std::fs::copy(b.join(f), sys.join(f)).unwrap();
        }
        let schema = ApiSetMap::parse("api-ms-win-core-synch-l1-2-0 = kernelbase.dll\n").unwrap();
        std::fs::write(
            sys.join(vmmate_pe::apiset::SCHEMA_DLL),
            schema.to_schema_dll(true),
        )
        .unwrap();
        for f in ["app.exe", "harf.dll"] {
            std::fs::copy(b.join(f), app.join(f)).unwrap();
        }
        let arm64 = pe_exporting(machine::ARM64, &["ScriptItemize"]);
        assert!(view_for(&Pe::parse(&arm64).unwrap(), machine::AMD64).is_none());
        std::fs::write(sys.join("usp10.dll"), &arm64).unwrap();
        let exe = app.join("app.exe");

        let r = check(
            &exe,
            search_dirs(&root, &exe, machine::AMD64, "win64", None),
            None,
        )
        .unwrap();
        assert!(r.loadable, "{:#?}", r.gaps);
        assert_eq!(
            kinds(&r),
            vec![("arm64_only_dll".to_string(), "usp10.dll".to_string())]
        );
        assert_eq!(
            (
                r.summary.arm64_only_dlls,
                r.summary.missing_dlls,
                r.summary.wrong_arch_dlls
            ),
            (1, 0, 0)
        );
        let g = &r.gaps[0];
        assert!(
            g.evidence.contains("loadable, not callable from x64"),
            "{}",
            g.evidence
        );
        assert!(
            g.evidence.contains("imported by harf.dll"),
            "{}",
            g.evidence
        );
        assert!(!g.next_steps.is_empty());
        let usp = r.modules.iter().find(|m| m.name == "usp10.dll").unwrap();
        assert_eq!((usp.from, usp.imports_missing), ("system32", 0));
        let harf = r.modules.iter().find(|m| m.name == "harf.dll").unwrap();
        assert_eq!(harf.imports_missing, 0);

        // The app's own plain ARM64 copy is skipped as on Windows: nothing serves the import.
        std::fs::rename(sys.join("usp10.dll"), app.join("usp10.dll")).unwrap();
        let r = check(
            &exe,
            search_dirs(&root, &exe, machine::AMD64, "win64", None),
            None,
        )
        .unwrap();
        assert!(!r.loadable);
        assert_eq!(
            kinds(&r),
            vec![
                ("missing_dll".to_string(), "usp10.dll".to_string()),
                ("wrong_arch_dll".to_string(), "usp10.dll".to_string())
            ]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fixture_app_reports_every_kind_of_import_gap() {
        let Some(root) = fixture_env("unit") else {
            return;
        };
        let exe = root.join("drive_c/apps/t/app.exe");
        let dirs = search_dirs(&root, &exe, machine::AMD64, "win64", None);
        let r = check(&exe, dirs, None).unwrap();
        let want: Vec<(String, String)> = [
            ("apiset_unresolved", "api-ms-win-vmmate-test-l1-1-0.dll"),
            ("import_cycle", "cyc1.dll <-> cyc2.dll"),
            ("missing_delay_dll", "lazy.dll"),
            ("missing_dll", "gone.dll"),
            ("missing_dll", "wrongarch.dll"),
            ("missing_import", "kernel32.dll!k_gone"),
            ("wrong_arch_dll", "wrongarch.dll"),
        ]
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        let got = kinds(&r);
        // The cycle is reported from whichever side the init DFS meets first.
        let got: Vec<(String, String)> = got
            .into_iter()
            .map(|(k, s)| {
                if s == "cyc2.dll <-> cyc1.dll" {
                    (k, "cyc1.dll <-> cyc2.dll".into())
                } else {
                    (k, s)
                }
            })
            .collect();
        assert_eq!(got, want, "{:#?}", r.gaps);
        assert!(!r.loadable);
        assert_eq!(r.machine, "x86_64");
        assert_eq!(r.summary.missing_symbols_in_app, 1);
        assert_eq!(r.summary.missing_symbols_in_system, 0);
        let from = |n: &str| r.modules.iter().find(|m| m.name == n).map(|m| m.from);
        assert_eq!(from("app.exe"), Some("exe"));
        assert_eq!(from("kernel32.dll"), Some("system32"));
        assert_eq!(from("present.dll"), Some("app"));
        assert_eq!(from("cyc2.dll"), Some("app"));
        assert!(r.gaps.iter().all(|g| !g.next_steps.is_empty()));
        // Only what a load touches is read: 7 images (exe, ntdll, kernel32, present, cyc1,
        // cyc2, the i686 wrongarch); never more than the files that exist.
        assert_eq!(r.files_read, 7, "{r:#?}");

        // Fix the environment the way an agent would: install the missing DLLs.
        let app = root.join("drive_c/apps/t");
        for f in ["gone", "lazy"] {
            let b = root.join("build");
            dll(
                "x86_64",
                &b,
                f,
                &format!("int {}_func(void) {{ return 0; }}\n", &f[..1]),
                &format!("LIBRARY {f}.dll\nEXPORTS\n{}_func\n", &f[..1]),
                &[],
            );
            std::fs::copy(b.join(format!("{f}.dll")), app.join(format!("{f}.dll"))).unwrap();
        }
        let dirs = search_dirs(&root, &exe, machine::AMD64, "win64", None);
        let r2 = check(&exe, dirs, None).unwrap();
        let k2 = kinds(&r2);
        assert!(
            !k2.iter()
                .any(|(k, s)| s == "gone.dll" || (k == "missing_delay_dll")),
            "{k2:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn manifest_asking_for_common_controls_v6_redirects_comctl32_to_winsxs() {
        let d = std::env::temp_dir().join(format!("vmm-ic-sxs-{}", crate::env::new_id()));
        let a = d.join(
            "amd64_microsoft.windows.common-controls_6595b64144ccf1df_6.0.2600.2982_none_deadbeef",
        );
        let x = d.join(
            "x86_microsoft.windows.common-controls_6595b64144ccf1df_6.0.2600.2982_none_deadbeef",
        );
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&x).unwrap();
        std::fs::write(a.join("comctl32.dll"), b"x").unwrap();
        std::fs::write(x.join("comctl32.dll"), b"x").unwrap();
        assert_eq!(
            comctl32_v6(&d, machine::AMD64),
            Some(a.join("comctl32.dll"))
        );
        assert_eq!(comctl32_v6(&d, machine::I386), Some(x.join("comctl32.dll")));
        assert_eq!(comctl32_v6(&d.join("nope"), machine::AMD64), None);
        // links the guest made are not followed: a newer "version" that is a link to a folder,
        // and the only version's DLL as a link
        let link = d.join(
            "amd64_microsoft.windows.common-controls_6595b64144ccf1df_6.9.9999.0_none_deadbeef",
        );
        std::os::unix::fs::symlink(&x, &link).unwrap();
        assert_eq!(
            comctl32_v6(&d, machine::AMD64),
            Some(a.join("comctl32.dll"))
        );
        std::fs::remove_file(a.join("comctl32.dll")).unwrap();
        std::os::unix::fs::symlink(x.join("comctl32.dll"), a.join("comctl32.dll")).unwrap();
        assert_eq!(comctl32_v6(&d, machine::AMD64), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A stub engine: only what the import check needs (no process is ever spawned).
    struct StubEngine {
        root: PathBuf,
        builtin: PathBuf,
    }

    impl crate::engine::Engine for StubEngine {
        fn name(&self) -> &'static str {
            "stub"
        }
        fn install_root(&self) -> &Path {
            &self.root
        }
        fn z_drive(&self) -> Option<PathBuf> {
            None
        }
        fn base_dir(&self, base: &str) -> Result<PathBuf> {
            Err(Error::NotFound(base.into()))
        }
        fn env_dir(&self, env_id: &str) -> PathBuf {
            self.root.join("prefixes").join(env_id)
        }
        fn run_cmd(
            &self,
            _: &str,
            _: &Path,
            _: &str,
            _: &[std::ffi::OsString],
        ) -> crate::engine::EngineCmd {
            unreachable!("the import check never runs anything")
        }
        fn exec_cmd(
            &self,
            _: &Path,
            _: &str,
            _: &[std::ffi::OsString],
        ) -> crate::engine::EngineCmd {
            unreachable!("the import check never runs anything")
        }
        fn blocking_dialog(&self, _: &serde_json::Value) -> Option<String> {
            None
        }
        fn stop_cmd(&self, _: &Path) -> crate::engine::EngineCmd {
            unreachable!("the import check never runs anything")
        }
        fn builtin_dll_dir(&self, _x64: bool) -> Option<PathBuf> {
            Some(self.builtin.clone())
        }
        fn check(&self) -> Result<()> {
            Ok(())
        }
    }

    /// MCP level: `tools/call check_imports` on an environment, through `mcp::handle`.
    #[test]
    fn mcp_check_imports_reports_gaps_and_caches() {
        use serde_json::json;
        let Some(root) = fixture_env("mcp") else {
            return;
        };
        let home = root.join("home");
        let builtin = root.join("builtin");
        std::fs::create_dir_all(home.join("envs")).unwrap();
        std::fs::create_dir_all(&builtin).unwrap();
        // gone.dll exists only among the engine's builtins: found via the builtin fallback.
        let b = root.join("build");
        dll(
            "x86_64",
            &b,
            "gone",
            "int g_func(void) { return 0; }\n",
            "LIBRARY gone.dll\nEXPORTS\ng_func\n",
            &[],
        );
        std::fs::copy(b.join("gone.dll"), builtin.join("gone.dll")).unwrap();
        let id = "0123456789abcdef";
        let meta = json!({"id": id, "engine": "stub", "base": "t", "dir": root, "created_ms": 0,
                          "helper_sha256": null, "arch": "win64"});
        std::fs::write(home.join(format!("envs/{id}.json")), meta.to_string()).unwrap();
        let engine = Box::new(StubEngine {
            root: root.join("engine"),
            builtin,
        });
        let rt = crate::runtime::Runtime::open(home, engine, Default::default()).unwrap();
        let call = |rt: &crate::runtime::Runtime, args: serde_json::Value| {
            let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                             "params": {"name": "check_imports", "arguments": args}});
            crate::mcp::handle(rt, &msg).unwrap()["result"].clone()
        };
        let r = call(&rt, json!({"env": id, "exe": "C:\\apps\\t\\app.exe"}));
        assert_eq!(r["isError"], false, "{r}");
        let v = &r["structuredContent"];
        assert_eq!(v["cached"], false);
        assert_eq!(v["exe"], "C:\\apps\\t\\app.exe");
        let gaps = v["gaps"].as_array().unwrap();
        let has = |k: &str, s: &str| gaps.iter().any(|g| g["kind"] == k && g["subject"] == s);
        assert!(has("missing_import", "kernel32.dll!k_gone"), "{gaps:#?}");
        assert!(has("missing_dll", "wrongarch.dll"));
        assert!(
            !has("missing_dll", "gone.dll"),
            "builtin fallback: {gaps:#?}"
        );
        let gone = v["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == "gone.dll");
        assert_eq!(gone.unwrap()["from"], "builtin");
        // Unchanged environment: served from the cache.
        let again = call(&rt, json!({"env": id, "exe": "C:\\apps\\t\\app.exe"}));
        assert_eq!(again["structuredContent"]["cached"], true);
        assert_eq!(again["structuredContent"]["gaps"], v["gaps"]);
        // Errors keep the stable kinds.
        let nf = call(&rt, json!({"env": id, "exe": "C:\\apps\\t\\nope.exe"}));
        assert_eq!(nf["structuredContent"]["error"]["kind"], "not_found");
        let pv = call(&rt, json!({"env": id, "exe": "D:\\x.exe"}));
        assert_eq!(pv["structuredContent"]["error"]["kind"], "policy_violation");
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pe_machine_and_imports_file_skips_large_text_reads_delay_and_handles_edges() {
        const TEXT_RVA: u32 = 0x1000;
        const TEXT_SIZE: usize = 0x6_0000; // 384 KiB executable .text (> 256 KiB threshold)
        const TEXT_RAW: usize = 0x200;
        const RDATA_RVA: u32 = 0x6_1000;
        const RDATA_SIZE: usize = 0x1000;
        const RDATA_RAW: usize = TEXT_RAW + TEXT_SIZE;
        const TOTAL_LEN: usize = RDATA_RAW + RDATA_SIZE;

        let mut pe = vec![0u8; TOTAL_LEN];
        let w16 = |b: &mut [u8], o: usize, x: u16| b[o..o + 2].copy_from_slice(&x.to_le_bytes());
        let w32 = |b: &mut [u8], o: usize, x: u32| b[o..o + 4].copy_from_slice(&x.to_le_bytes());
        let w64 = |b: &mut [u8], o: usize, x: u64| b[o..o + 8].copy_from_slice(&x.to_le_bytes());

        pe[..2].copy_from_slice(b"MZ");
        let lfanew = 0x40usize;
        w32(&mut pe, 0x3c, lfanew as u32);
        pe[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
        let fh = lfanew + 4;
        let opt_size = 112 + 16 * 8;
        w16(&mut pe, fh, machine::AMD64);
        w16(&mut pe, fh + 2, 2);
        w16(&mut pe, fh + 16, opt_size as u16);
        w16(&mut pe, fh + 18, 0x22);
        let o = fh + 20;
        w16(&mut pe, o, 0x20b);
        w64(&mut pe, o + 24, 0x1_4000_0000);
        w32(&mut pe, o + 32, 0x1000);
        w32(&mut pe, o + 36, 0x200);
        w32(&mut pe, o + 56, 0x7_0000);
        w32(&mut pe, o + 60, 0x200);
        w16(&mut pe, o + 68, 2);
        w32(&mut pe, o + 108, 16);
        // Dir 1 (IMPORT) and Dir 13 (DELAY_IMPORT) both live in .rdata.
        w32(&mut pe, o + 112 + 8, RDATA_RVA);
        w32(&mut pe, o + 112 + 12, 40);
        w32(&mut pe, o + 112 + 13 * 8, RDATA_RVA + 0x100);
        w32(&mut pe, o + 112 + 13 * 8 + 4, 64);

        let st0 = o + opt_size;
        pe[st0..st0 + 5].copy_from_slice(b".text");
        w32(&mut pe, st0 + 8, TEXT_SIZE as u32);
        w32(&mut pe, st0 + 12, TEXT_RVA);
        w32(&mut pe, st0 + 16, TEXT_SIZE as u32);
        w32(&mut pe, st0 + 20, TEXT_RAW as u32);
        w32(&mut pe, st0 + 36, SCN_MEM_EXECUTE | 0x4000_0020);

        let st1 = st0 + 40;
        pe[st1..st1 + 6].copy_from_slice(b".rdata");
        w32(&mut pe, st1 + 8, RDATA_SIZE as u32);
        w32(&mut pe, st1 + 12, RDATA_RVA);
        w32(&mut pe, st1 + 16, RDATA_SIZE as u32);
        w32(&mut pe, st1 + 20, RDATA_RAW as u32);
        w32(&mut pe, st1 + 36, 0x4000_0040);

        // Static import: KERNEL32.dll
        w32(&mut pe, RDATA_RAW, RDATA_RVA + 0x200);
        w32(&mut pe, RDATA_RAW + 12, RDATA_RVA + 0x300);
        w32(&mut pe, RDATA_RAW + 16, RDATA_RVA + 0x200);
        w64(&mut pe, RDATA_RAW + 0x200, (1u64 << 63) | 1);
        pe[RDATA_RAW + 0x300..RDATA_RAW + 0x300 + 13].copy_from_slice(b"KERNEL32.dll\0");

        // Delay import (RVA-based): D3DX9_43.DLL
        w32(&mut pe, RDATA_RAW + 0x100, 1);
        w32(&mut pe, RDATA_RAW + 0x104, RDATA_RVA + 0x320);
        w32(&mut pe, RDATA_RAW + 0x108, RDATA_RVA + 0x240);
        w32(&mut pe, RDATA_RAW + 0x10c, RDATA_RVA + 0x220);
        w32(&mut pe, RDATA_RAW + 0x110, RDATA_RVA + 0x220);
        w64(&mut pe, RDATA_RAW + 0x220, (1u64 << 63) | 1);
        pe[RDATA_RAW + 0x320..RDATA_RAW + 0x320 + 13].copy_from_slice(b"D3DX9_43.DLL\0");

        let dir = std::env::temp_dir().join(format!("vmm-ic-large-{}", crate::env::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.dll");
        std::fs::write(&path, &pe).unwrap();
        let f = std::fs::File::open(&path).unwrap();

        let start = 1024 * 1024u64;
        let mut budget = start;
        let (m, names) = pe_machine_and_imports_file(&f, &mut budget).unwrap();
        assert_eq!(m, machine::AMD64);
        assert_eq!(names, vec!["kernel32.dll", "d3dx9_43.dll"]);
        let spent = start - budget;
        assert!(
            spent < pe.len() as u64,
            "expected partial read, spent {spent} of {}",
            pe.len()
        );
        assert_eq!(spent, (64 << 10) + RDATA_SIZE as u64);

        // Budget runs out after reading HEAD (before .rdata) -> None.
        let mut tight = (64 << 10) + 512;
        assert_eq!(pe_machine_and_imports_file(&f, &mut tight), None);
        // Budget too small even for HEAD -> None.
        let mut tiny = 1024u64;
        assert_eq!(pe_machine_and_imports_file(&f, &mut tiny), None);

        // A section with virtual_address near u32::MAX must not panic.
        let mut bad = pe.clone();
        w32(&mut bad, st1 + 12, u32::MAX - 0xfff);
        w32(&mut bad, st1 + 8, 0x2000);
        let bad_path = dir.join("high_va.dll");
        std::fs::write(&bad_path, &bad).unwrap();
        let mut b2 = start;
        assert_eq!(
            pe_machine_and_imports_file(&std::fs::File::open(&bad_path).unwrap(), &mut b2),
            None
        );
        w32(&mut bad, o + 56, u32::MAX);
        std::fs::write(&bad_path, &bad).unwrap();
        let mut b3 = start;
        assert_eq!(
            pe_machine_and_imports_file(&std::fs::File::open(&bad_path).unwrap(), &mut b3),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
