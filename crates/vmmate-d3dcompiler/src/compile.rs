//! The compile family's front end (block DC1, docs/designs/d3dcompiler-rust.md §DC1): D3DCompile,
//! D3DCompile2, D3DCompileFromFile and D3DAssemble look the call up in the persistent cache
//! ([`crate::cache`]) and run the backend ([`backend`]: Wine's copy, or the Microsoft copy the app
//! ships) only on a miss. The backend preprocesses; the [`include::Recorder`] it gets as its
//! ID3DInclude records which files it read, which is the manifest a later call replays.

pub mod backend;
pub mod include;

use crate::cache::flight::{Flights, Ticket};
use crate::cache::key::{self, Key, Request};
use crate::cache::store::{Entry, Store, Variant};
use crate::cache::{STATS, Stats};
use core::ffi::c_void;
use include::{Recorder, Source};

/// Variants a lookup replays before giving up (each replay re-opens the includes).
pub const MAX_REPLAYS: usize = crate::cache::store::MAX_VARIANTS;

const S_OK: i32 = 0;

/// What the backend gave: its HRESULT and its blobs (owned COM references, either may be null).
pub struct Out {
    pub hr: i32,
    pub code: *mut c_void,
    pub errors: *mut c_void,
}

/// Looks `k1` up: replays up to [`MAX_REPLAYS`] manifest variants and reads the result of the
/// first that matches.
pub fn lookup(store: &Store, k1: &Key, main: *const c_void, src: &mut dyn Source) -> Option<Entry> {
    let m = store.read_manifest(k1).ok()?;
    for v in m.variants.iter().take(MAX_REPLAYS) {
        if !include::replay(src, main, &v.events) {
            continue;
        }
        if let Ok(e) = store.read_result(&v.result) {
            store.touch(k1, &v.result);
            return Some(e);
        }
    }
    None
}

/// The bytes of a backend blob (copied: the blob stays the app's).
///
/// # Safety
/// `b` is null or a live ID3D10Blob.
unsafe fn blob_bytes(b: *mut c_void) -> Option<Vec<u8>> {
    // SAFETY: by contract.
    unsafe { crate::blob::foreign_bytes(b.cast()) }.map(<[u8]>::to_vec)
}

/// A cached result as the backend would have returned it: S_OK and new blobs.
pub fn from_entry(e: &Entry) -> Out {
    let code: *mut c_void = crate::api::blob(&e.code).map_or(core::ptr::null_mut(), |b| b.cast());
    let errors: *mut c_void = e
        .errors
        .as_ref()
        .and_then(|b| crate::api::blob(b).ok())
        .map_or(core::ptr::null_mut(), |b| b.cast());
    Out {
        hr: if code.is_null() {
            crate::com::E_OUTOFMEMORY
        } else {
            S_OK
        },
        code,
        errors,
    }
}

/// Serves one call: a hit from the cache, else `compile` (the backend, given the include
/// pointer to pass on: the Recorder, or null without includes), whose result is stored when it
/// is cacheable (S_OK, a code blob, and every include call recorded cleanly).
///
/// `main` is the source pointer the app passed (an include's parent may be it).
pub fn run(
    store: &Store,
    flights: &Flights,
    req: &Request<'_>,
    main: *const c_void,
    src: &mut dyn Source,
    compile: &mut dyn FnMut(*mut c_void) -> Out,
) -> Out {
    let k1 = key::direct(req);
    if let Some(e) = lookup(store, &k1, main, src) {
        Stats::bump(&STATS.hits);
        return from_entry(&e);
    }
    let ticket = flights.enter(&k1);
    if matches!(ticket, Ticket::Waited | Ticket::Leader(_))
        && let Some(e) = lookup(store, &k1, main, src)
    {
        Stats::bump(&STATS.hits);
        return from_entry(&e);
    }
    Stats::bump(&STATS.misses);
    let with_includes = req.include != key::IncludeMode::None;
    let mut rec = Recorder::new(src, main);
    let out = compile(if with_includes {
        rec.as_include()
    } else {
        core::ptr::null_mut()
    });
    rec.finish();
    if out.hr != S_OK {
        Stats::bump(&STATS.failed);
        return out;
    }
    if out.code.is_null() || !rec.ok {
        Stats::bump(&STATS.uncacheable);
        return out;
    }
    // SAFETY: the backend's blobs, live (we hold its references).
    let (Some(code), errors) = (unsafe { blob_bytes(out.code) }, unsafe {
        blob_bytes(out.errors)
    }) else {
        Stats::bump(&STATS.uncacheable);
        return out;
    };
    let k2 = key::result(&k1, &rec.events);
    let events = core::mem::take(&mut rec.events);
    if store.write_result(&k2, &Entry { code, errors })
        && store.add_variant(&k1, Variant { events, result: k2 })
    {
        Stats::bump(&STATS.stores);
        trim_after_store(store);
    }
    drop(ticket);
    out
}

/// Trims after a store on its own thread: the process's first store (the hourly stamp gates
/// it across processes), and every time this process wrote a tenth of the bound since its last
/// trim (no stamp). Returns the trim thread (tests join it).
fn trim_after_store(store: &Store) -> Option<std::thread::JoinHandle<()>> {
    static FIRST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let force = store.over_budget();
    if !force && FIRST.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let s = store.clone();
    std::thread::Builder::new()
        .name("d3dc-cache-trim".into())
        .spawn(move || if force { s.trim_now() } else { s.trim() })
        .ok()
}

/// D3DCompile's defines: (name, definition) C-string pairs ending in a NULL name.
///
/// # Safety
/// `defines` is null or such an array.
pub unsafe fn defines(defines: *const c_void) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    let mut out = Vec::new();
    let mut d = defines.cast::<[*const core::ffi::c_char; 2]>();
    while !d.is_null() {
        // SAFETY: a NULL-name-terminated array by contract.
        let [n, v] = unsafe { *d };
        if n.is_null() {
            break;
        }
        // SAFETY: C strings by contract.
        let n = unsafe { core::ffi::CStr::from_ptr(n) }.to_bytes().to_vec();
        // SAFETY: as above.
        let v = (!v.is_null()).then(|| unsafe { core::ffi::CStr::from_ptr(v) }.to_bytes().to_vec());
        out.push((n, v));
        // SAFETY: the terminator is still ahead.
        d = unsafe { d.add(1) };
    }
    out
}

/// D3DCOMPILE_DEBUG: debug info may name the current directory.
const D3DCOMPILE_DEBUG: u32 = 1;

/// One compile-family call as the app made it.
pub struct Call<'a> {
    pub kind: key::Kind,
    pub data: *const c_void,
    pub size: usize,
    pub name: *const core::ffi::c_char,
    pub defines: *const c_void,
    pub include: *mut c_void,
    pub entry: *const core::ffi::c_char,
    pub target: *const core::ffi::c_char,
    pub flags1: u32,
    pub flags2: u32,
    pub secondary_flags: u32,
    pub secondary: Option<&'a [u8]>,
    pub code: *mut *mut c_void,
    pub errors: *mut *mut c_void,
    /// D3DCompileFromFile's path (the STANDARD include base when its source has no directory).
    pub file: Option<&'a std::path::Path>,
}

fn flights() -> &'static Flights {
    static F: std::sync::OnceLock<Flights> = std::sync::OnceLock::new();
    F.get_or_init(Flights::default)
}

/// Releases a COM object (IUnknown::Release, slot 2).
///
/// # Safety
/// `p` is null or a live COM object.
pub unsafe fn release(p: *mut c_void) {
    if p.is_null() {
        return;
    }
    // SAFETY: a COM object: its first word is the vtable, slot 2 Release(this).
    unsafe {
        let vt = *p.cast::<*const unsafe extern "system" fn(*mut c_void) -> u32>();
        (*vt.add(2))(p);
    }
}

/// # Safety
/// `p` is null or a C string.
unsafe fn cstr<'a>(p: *const core::ffi::c_char) -> Option<&'a [u8]> {
    // SAFETY: by contract.
    (!p.is_null()).then(|| unsafe { core::ffi::CStr::from_ptr(p) }.to_bytes())
}

/// Serves a compile-family call through the cache; None declines it to Wine's copy (no
/// backend, or arguments the backend should answer itself).
///
/// # Safety
/// The export's contract for every pointer in `c`.
pub unsafe fn serve(c: &Call<'_>) -> Option<i32> {
    // SAFETY: the caller's contract.
    let hr = unsafe { serve_call(c) }?;
    Stats::report();
    Some(hr)
}

/// [`serve`] without the statistics line.
unsafe fn serve_call(c: &Call<'_>) -> Option<i32> {
    let (b, store) = backend::get()?;
    if c.code.is_null() || (c.data.is_null() && c.size != 0) {
        return None;
    }
    let call_backend = |include: *mut c_void| -> Option<Out> {
        let mut code = core::ptr::null_mut();
        let mut errors = core::ptr::null_mut();
        let (sec, sec_len) = c
            .secondary
            .map_or((core::ptr::null(), 0), |s| (s.as_ptr().cast(), s.len()));
        // SAFETY: the backend function for this call kind, with the app's own arguments except
        // the include (ours or the app's) and the out pointers (locals).
        let hr = unsafe {
            match c.kind {
                key::Kind::Assemble => (b.assemble?)(
                    c.data,
                    c.size,
                    c.name,
                    c.defines,
                    include,
                    c.flags1,
                    &raw mut code,
                    &raw mut errors,
                ),
                key::Kind::Compile => match (b.compile, b.compile2) {
                    (Some(f), _) if c.secondary.is_none() && c.secondary_flags == 0 => f(
                        c.data,
                        c.size,
                        c.name,
                        c.defines,
                        include,
                        c.entry,
                        c.target,
                        c.flags1,
                        c.flags2,
                        &raw mut code,
                        &raw mut errors,
                    ),
                    (_, Some(f)) => f(
                        c.data,
                        c.size,
                        c.name,
                        c.defines,
                        include,
                        c.entry,
                        c.target,
                        c.flags1,
                        c.flags2,
                        c.secondary_flags,
                        sec,
                        sec_len,
                        &raw mut code,
                        &raw mut errors,
                    ),
                    _ => return None,
                },
            }
        };
        Some(Out { hr, code, errors })
    };
    if c.kind == key::Kind::Assemble && b.assemble.is_none() {
        return None;
    }
    // SAFETY: C strings by contract.
    let (name, entry, target) = unsafe { (cstr(c.name), cstr(c.entry), cstr(c.target)) };
    let mode = match c.include as usize {
        0 => key::IncludeMode::None,
        1 => key::IncludeMode::Standard,
        _ => key::IncludeMode::App,
    };
    let finish = |o: Out| -> i32 {
        // SAFETY: out pointers by contract (code checked non-null).
        unsafe {
            *c.code = o.code;
            if c.errors.is_null() {
                release(o.errors);
            } else {
                *c.errors = o.errors;
            }
        }
        o.hr
    };
    // STANDARD includes resolve through our file resolver (Wine's rule), ASCII names only; the
    // Microsoft backend keeps its own resolver, uncached
    if mode == key::IncludeMode::Standard
        && (b.which == backend::Which::App || !name.is_none_or(<[u8]>::is_ascii))
    {
        return Some(finish(call_backend(c.include)?));
    }
    let cwd = (mode == key::IncludeMode::Standard || c.flags1 & D3DCOMPILE_DEBUG != 0)
        .then(|| std::env::current_dir().ok())
        .flatten()
        .map(|d| d.to_string_lossy().into_owned().into_bytes());
    let source: &[u8] = if c.size == 0 {
        &[]
    } else {
        // SAFETY: `size` bytes at `data` by contract.
        unsafe { core::slice::from_raw_parts(c.data.cast::<u8>(), c.size) }
    };
    // SAFETY: the defines array by contract.
    let defs = unsafe { defines(c.defines) };
    let req = Request {
        backend: &b.id,
        version: crate::VERSION,
        kind: c.kind,
        name,
        source,
        defines: &defs,
        include: mode,
        entry,
        target,
        flags1: c.flags1,
        flags2: c.flags2,
        secondary_flags: c.secondary_flags,
        secondary: c.secondary,
        cwd: cwd.as_deref(),
    };
    let mut none = include::NoSource;
    let mut app = include::AppSource(c.include.cast());
    let mut files = include::FileSource::new(match (c.file, name) {
        (Some(f), _) => f
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default(),
        (None, Some(n)) => std::path::Path::new(&*String::from_utf8_lossy(n))
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default(),
        (None, None) => std::path::PathBuf::new(),
    });
    let src: &mut dyn Source = match mode {
        key::IncludeMode::None => &mut none,
        key::IncludeMode::App => &mut app,
        key::IncludeMode::Standard => &mut files,
    };
    let mut failed = false;
    let o = run(store, flights(), &req, c.data, src, &mut |inc| {
        call_backend(inc).unwrap_or_else(|| {
            failed = true;
            Out {
                hr: crate::com::E_FAIL,
                code: core::ptr::null_mut(),
                errors: core::ptr::null_mut(),
            }
        })
    });
    if failed {
        return None;
    }
    Some(finish(o))
}

#[cfg(test)]
mod tests;
