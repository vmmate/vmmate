//! The backend that compiles on a miss: the Microsoft copy the app ships beside its exe
//! (`<exe dir>\d3dcompiler_<n>.dll`, x64 for the EC and x86_64 faces, i386 for x86), copied into
//! the cache root under its own name and loaded from there, or Wine's copy
//! (`d3dcompiler_<n>_wine.dll`). `VMMATE_D3DCOMPILER_BACKEND=wine` forces Wine's, `=app` requires
//! the app's (no app copy: no backend, the call goes to Wine uncached).
//!
//! The backend's identity is a SHA-256: for Wine, over its files (Wine's copy and wined3d.dll,
//! which it imports) memoised in the cache root per (path, size, mtime) so a process does not
//! hash megabytes on its first compile, plus ntdll's build id; for the app copy, over the bytes
//! loaded.

use crate::cache::key::Key;
use crate::cache::store::Store;
use core::ffi::{c_char, c_void};
use std::path::{Path, PathBuf};

pub type CompileFn = unsafe extern "system" fn(
    *const c_void,
    usize,
    *const c_char,
    *const c_void,
    *mut c_void,
    *const c_char,
    *const c_char,
    u32,
    u32,
    *mut *mut c_void,
    *mut *mut c_void,
) -> i32;
pub type Compile2Fn = unsafe extern "system" fn(
    *const c_void,
    usize,
    *const c_char,
    *const c_void,
    *mut c_void,
    *const c_char,
    *const c_char,
    u32,
    u32,
    u32,
    *const c_void,
    usize,
    *mut *mut c_void,
    *mut *mut c_void,
) -> i32;
pub type AssembleFn = unsafe extern "system" fn(
    *const c_void,
    usize,
    *const c_char,
    *const c_void,
    *mut c_void,
    u32,
    *mut *mut c_void,
    *mut *mut c_void,
) -> i32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Which {
    Wine,
    App,
}

pub struct Backend {
    pub which: Which,
    pub id: Key,
    pub compile: Option<CompileFn>,
    pub compile2: Option<Compile2Fn>,
    pub assemble: Option<AssembleFn>,
}

/// The cache root: `VMMATE_D3DCOMPILER_CACHE_DIR`, else `%LOCALAPPDATA%\vmmate\d3dcompiler`
/// (per prefix). A root must never be shared between prefixes: entries are trusted as written,
/// so any prefix that can write a shared root could plant results (or a backend copy) for the
/// others. The controller forwards the switch only as a per-prefix path.
#[must_use]
pub fn cache_root() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("VMMATE_D3DCOMPILER_CACHE_DIR").filter(|d| !d.is_empty()) {
        return Some(d.into());
    }
    let l = std::env::var_os("LOCALAPPDATA").filter(|d| !d.is_empty())?;
    Some(Path::new(&l).join("vmmate").join("d3dcompiler"))
}

/// The size bound in bytes (`VMMATE_D3DCOMPILER_CACHE_MB`, default 256).
#[must_use]
pub fn cache_bytes() -> u64 {
    std::env::var("VMMATE_D3DCOMPILER_CACHE_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(256)
        .saturating_mul(1 << 20)
}

/// The machine a backend must be for this face.
#[must_use]
pub const fn machine() -> u16 {
    if cfg!(target_arch = "x86") {
        0x14c
    } else if cfg!(target_arch = "aarch64") && !cfg!(target_arch = "arm64ec") {
        0xaa64
    } else {
        0x8664
    }
}

/// Whether `f` is a PE DLL for `machine` that is not a Wine builtin (Wine's builtins carry
/// "Wine builtin DLL" after the DOS header).
#[must_use]
pub fn native_pe(f: &[u8], machine: u16) -> bool {
    if f.get(..2) != Some(b"MZ") || f.get(0x40..0x50) == Some(b"Wine builtin DLL") {
        return false;
    }
    let Some(off) = f
        .get(0x3c..0x40)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_le_bytes)
    else {
        return false;
    };
    let off = off as usize;
    let (Some(sig), Some(m), Some(ch)) = (
        f.get(off..off.wrapping_add(4)),
        f.get(off.wrapping_add(4)..off.wrapping_add(6)),
        f.get(off.wrapping_add(22)..off.wrapping_add(24)),
    ) else {
        return false;
    };
    sig == b"PE\0\0"
        && u16::from_le_bytes([m[0], m[1]]) == machine
        && u16::from_le_bytes([ch[0], ch[1]]) & 0x2000 != 0
}

/// The identity of the files at `paths`: memoised under `root/backends` by each file's (path,
/// size, mtime); computed (and memoised) from their bytes otherwise.
pub fn identity(root: &Path, paths: &[PathBuf]) -> Option<Key> {
    use crate::cache::key::{hex, sha256};
    let mut stat = Vec::new();
    for p in paths {
        let md = std::fs::metadata(p).ok()?;
        let t = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        stat.extend_from_slice(p.to_string_lossy().as_bytes());
        stat.push(0);
        stat.extend_from_slice(&md.len().to_le_bytes());
        stat.extend_from_slice(&t.to_le_bytes());
    }
    let memo = root
        .join("backends")
        .join(format!("{}.id", hex(&sha256(&stat)[..16])));
    if let Ok(b) = std::fs::read(&memo)
        && let Ok(k) = <Key>::try_from(b.as_slice())
    {
        return Some(k);
    }
    let mut all = Vec::new();
    for p in paths {
        let b = std::fs::read(p).ok()?;
        all.extend_from_slice(&sha256(&b));
    }
    let k = sha256(&all);
    let _ = std::fs::create_dir_all(memo.parent()?);
    let tmp = memo.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, k).is_err() || std::fs::rename(&tmp, &memo).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Some(k)
}

/// The process's backend and store (resolved once; None: the compile family declines).
pub fn get() -> Option<&'static (Backend, Store)> {
    static B: std::sync::OnceLock<Option<(Backend, Store)>> = std::sync::OnceLock::new();
    B.get_or_init(|| {
        let root = cache_root()?;
        let b = sys::resolve(&root)?;
        let s = Store::new(&root, &b.id, cache_bytes());
        Some((b, s))
    })
    .as_ref()
}

#[cfg(windows)]
mod sys {
    use super::{AssembleFn, Backend, Compile2Fn, CompileFn, Which};
    use core::ffi::c_void;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleFileNameW(m: *mut c_void, buf: *mut u16, n: u32) -> u32;
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetModuleHandleExW(flags: u32, name: *const u16, out: *mut *mut c_void) -> i32;
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
    }

    const FROM_ADDRESS: u32 = 4;
    const UNCHANGED_REFCOUNT: u32 = 2;
    const SEARCH_DLL_LOAD_DIR: u32 = 0x100;
    const SEARCH_SYSTEM32: u32 = 0x800;

    fn wide(p: &std::ffi::OsStr) -> Vec<u16> {
        p.encode_wide().chain(core::iter::once(0)).collect()
    }

    fn module_path(h: *mut c_void) -> Option<PathBuf> {
        let mut buf = vec![0u16; 32768];
        // SAFETY: a module handle (or null: the exe) and a buffer of buf.len() units.
        let n = unsafe { GetModuleFileNameW(h, buf.as_mut_ptr(), buf.len() as u32) } as usize;
        (n > 0 && n < buf.len()).then(|| std::ffi::OsString::from_wide(&buf[..n]).into())
    }

    fn module_of(addr: usize) -> Option<*mut c_void> {
        let mut h = core::ptr::null_mut();
        // SAFETY: FROM_ADDRESS takes any address; out is a local.
        let ok = unsafe {
            GetModuleHandleExW(
                FROM_ADDRESS | UNCHANGED_REFCOUNT,
                addr as *const u16,
                &raw mut h,
            )
        };
        (ok != 0).then_some(h)
    }

    fn ours() -> Option<*mut c_void> {
        module_of(ours as fn() -> Option<*mut c_void> as usize)
    }

    fn same_file(a: &Path, b: &Path) -> bool {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }

    pub fn resolve(root: &Path) -> Option<Backend> {
        let mode = std::env::var("VMMATE_D3DCOMPILER_BACKEND").unwrap_or_default();
        if mode != "wine" {
            if let Some(b) = app(root) {
                return Some(b);
            }
            if mode == "app" {
                return None;
            }
        }
        wine(root)
    }

    /// ntdll's `wine_get_build_id()`: the engine build, so an update that keeps the prefix's
    /// system32 copies (placeholders of the real builtins) still changes the id. The app
    /// backend's id has it too: Microsoft's compiler runs over Wine's CRT (constant folding).
    fn build_id() -> Option<Vec<u8>> {
        // SAFETY: NUL-terminated names; the export returns a static C string.
        unsafe {
            let nt = GetModuleHandleW(wide("ntdll.dll".as_ref()).as_ptr());
            if nt.is_null() {
                return None;
            }
            let f = GetProcAddress(nt, c"wine_get_build_id".as_ptr().cast());
            if f.is_null() {
                return None;
            }
            let f = core::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn() -> *const core::ffi::c_char,
            >(f);
            let s = f();
            (!s.is_null()).then(|| core::ffi::CStr::from_ptr(s).to_bytes().to_vec())
        }
    }

    fn wine(root: &Path) -> Option<Backend> {
        let m = &crate::exports::D3DCOMPILER;
        let compile = m.wine_proc("D3DCompile");
        let compile2 = m.wine_proc("D3DCompile2");
        let assemble = m.wine_proc("D3DAssemble");
        let any = compile.or(compile2).or(assemble)?;
        let mut files = vec![module_path(module_of(any)?)?];
        // SAFETY: a NUL-terminated name.
        let w = unsafe { GetModuleHandleW(wide("wined3d.dll".as_ref()).as_ptr()) };
        if w.is_null() {
            return None;
        }
        files.push(module_path(w)?);
        let mut id = super::identity(root, &files)?.to_vec();
        id.extend_from_slice(&build_id()?);
        Some(Backend {
            which: Which::Wine,
            id: crate::cache::key::sha256(&id),
            compile: compile.map(|a| {
                // SAFETY: Wine's D3DCompile has this signature.
                unsafe { core::mem::transmute::<usize, CompileFn>(a) }
            }),
            compile2: compile2.map(|a| {
                // SAFETY: Wine's D3DCompile2 has this signature.
                unsafe { core::mem::transmute::<usize, Compile2Fn>(a) }
            }),
            assemble: assemble.map(|a| {
                // SAFETY: Wine's D3DAssemble has this signature.
                unsafe { core::mem::transmute::<usize, AssembleFn>(a) }
            }),
        })
    }

    fn app(root: &Path) -> Option<Backend> {
        let exe = module_path(core::ptr::null_mut())?;
        let name = format!("d3dcompiler_{}.dll", crate::VERSION);
        let cand = exe.parent()?.join(&name);
        if let Some(us) = ours().and_then(module_path)
            && same_file(&us, &cand)
        {
            return None;
        }
        // SAFETY: a NUL-terminated name.
        let front = unsafe { GetModuleHandleW(wide(name.as_ref()).as_ptr()) };
        if !front.is_null()
            && let Some(f) = module_path(front)
            && same_file(&f, &cand)
        {
            return None;
        }
        let bytes = std::fs::read(&cand).ok()?;
        if !super::native_pe(&bytes, super::machine()) {
            return None;
        }
        let mut idb = crate::cache::key::sha256(&bytes).to_vec();
        idb.extend_from_slice(&build_id().unwrap_or_default());
        let id = crate::cache::key::sha256(&idb);
        let dir = root.join("backends");
        let copy = dir.join(format!(
            "vmmate-msd3dc-{}.dll",
            crate::cache::key::hex(&id[..8])
        ));
        if std::fs::read(&copy).ok().as_deref() != Some(bytes.as_slice()) {
            std::fs::create_dir_all(&dir).ok()?;
            let tmp = copy.with_extension(format!("{}.tmp", std::process::id()));
            if std::fs::write(&tmp, &bytes).is_err() || std::fs::rename(&tmp, &copy).is_err() {
                let _ = std::fs::remove_file(&tmp);
                return None;
            }
        }
        // SAFETY: a NUL-terminated path; the module stays loaded for the process.
        let h = unsafe {
            LoadLibraryExW(
                wide(copy.as_os_str()).as_ptr(),
                core::ptr::null_mut(),
                SEARCH_DLL_LOAD_DIR | SEARCH_SYSTEM32,
            )
        };
        if h.is_null() || Some(h) == ours() {
            return None;
        }
        let proc = |n: &[u8]| {
            // SAFETY: a loaded module and a NUL-terminated name.
            let p = unsafe { GetProcAddress(h, n.as_ptr()) } as usize;
            (p != 0 && module_of(p) == Some(h)).then_some(p)
        };
        let compile = proc(b"D3DCompile\0");
        let compile2 = proc(b"D3DCompile2\0");
        let assemble = proc(b"D3DAssemble\0");
        compile.or(compile2)?;
        Some(Backend {
            which: Which::App,
            id,
            compile: compile.map(|a| {
                // SAFETY: d3dcompiler's D3DCompile has this signature.
                unsafe { core::mem::transmute::<usize, CompileFn>(a) }
            }),
            compile2: compile2.map(|a| {
                // SAFETY: d3dcompiler's D3DCompile2 has this signature.
                unsafe { core::mem::transmute::<usize, Compile2Fn>(a) }
            }),
            assemble: assemble.map(|a| {
                // SAFETY: d3dcompiler's D3DAssemble has this signature.
                unsafe { core::mem::transmute::<usize, AssembleFn>(a) }
            }),
        })
    }
}

#[cfg(not(windows))]
mod sys {
    /// Host builds (tests) have no backend; the tests drive [`crate::compile::run`] directly.
    pub fn resolve(_: &std::path::Path) -> Option<super::Backend> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pe(machine: u16, dll: bool, builtin: bool) -> Vec<u8> {
        let mut f = vec![0u8; 0x200];
        f[..2].copy_from_slice(b"MZ");
        f[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        if builtin {
            f[0x40..0x50].copy_from_slice(b"Wine builtin DLL");
        }
        f[0x80..0x84].copy_from_slice(b"PE\0\0");
        f[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        let ch: u16 = if dll { 0x2102 } else { 0x102 };
        f[0x96..0x98].copy_from_slice(&ch.to_le_bytes());
        f
    }

    #[test]
    fn native_pe_checks() {
        assert!(native_pe(&pe(0x8664, true, false), 0x8664));
        assert!(!native_pe(&pe(0x8664, true, true), 0x8664), "Wine builtin");
        assert!(!native_pe(&pe(0x14c, true, false), 0x8664), "machine");
        assert!(!native_pe(&pe(0x8664, false, false), 0x8664), "not a DLL");
        let mut bad = pe(0x8664, true, false);
        bad[0x3c..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(!native_pe(&bad, 0x8664));
        assert!(!native_pe(b"MZ", 0x8664));
    }

    #[test]
    fn identity_is_memoised_and_follows_the_file() {
        let d = std::env::temp_dir().join(format!("vmmate-d3dc-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("b.dll");
        std::fs::write(&f, b"one").unwrap();
        let a = identity(&d, core::slice::from_ref(&f)).unwrap();
        assert_eq!(identity(&d, core::slice::from_ref(&f)), Some(a));
        assert_eq!(std::fs::read_dir(d.join("backends")).unwrap().count(), 1);
        std::fs::write(&f, b"two!").unwrap();
        assert_ne!(
            identity(&d, core::slice::from_ref(&f)),
            Some(a),
            "size changed"
        );
        let g = d.join("w.dll");
        std::fs::write(&g, b"x").unwrap();
        assert_ne!(identity(&d, &[f.clone(), g]), identity(&d, &[f]));
        let _ = std::fs::remove_dir_all(&d);
    }
}
