//! CLSID_FileOpenDialog and CLSID_FileSaveDialog: Qt, .NET and Chromium use these, not
//! GetOpenFileName. Each object wraps Wine's: every setter also goes to Wine's object, so that
//! falling back is simply calling Wine's Show. `Show` runs the Mac panel when it can.
//!
//! Events: the panel raises none, so an object with an advised sink shows Wine's dialog. Sinks are
//! kept here and handed to Wine's object at its first `Show`; after that every `Advise` and
//! `Unadvise` goes to Wine's object too, under the cookie Wine gave. Any other
//! interface (IFileDialogCustomize above all), `SetFilter` or `SetSaveAsItem` means app code inside
//! the dialog: that object's `Show` stays Wine's for good. So does FOS_PICKFOLDERS (no folder grant
//! without a session restart, design 2.4).

use super::flow::{self, Outcome};
use super::sys;
use core::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use vmmate_filewire::{Filter, Kind, MAX_FILTERS, MAX_PICKS, Request};

/// A COM GUID.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Guid(u32, u16, u16, [u8; 8]);

const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> Guid {
    Guid(a, b, c, d)
}

const CLSID_OPEN: Guid = guid(
    0xDC1C5A9C,
    0xE88A,
    0x4DDE,
    [0xA5, 0xA1, 0x60, 0xF8, 0x2A, 0x20, 0xAE, 0xF7],
);
const CLSID_SAVE: Guid = guid(
    0xC0B4E2F3,
    0xBA21,
    0x4773,
    [0x8D, 0xBA, 0x33, 0x5E, 0xC9, 0x46, 0xEB, 0x8B],
);
const IID_UNKNOWN: Guid = guid(0, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_CLASSFACTORY: Guid = guid(1, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_MODAL: Guid = guid(
    0xB4DB1657,
    0x70D7,
    0x485E,
    [0x8E, 0x3E, 0x6F, 0xCB, 0x5A, 0x5C, 0x18, 0x02],
);
const IID_DIALOG: Guid = guid(
    0x42F85136,
    0xDB7E,
    0x439C,
    [0x85, 0xF1, 0xE4, 0x07, 0x5D, 0x13, 0x5F, 0xC8],
);
const IID_OPEN: Guid = guid(
    0xD57C7288,
    0xD4AD,
    0x4768,
    [0xBE, 0x02, 0x9D, 0x96, 0x95, 0x32, 0xD9, 0x60],
);
const IID_SAVE: Guid = guid(
    0x84BCCD23,
    0x5FDE,
    0x4CDB,
    [0xAE, 0xA4, 0xAF, 0x64, 0xB8, 0x3D, 0x78, 0xAB],
);
const IID_SHELLITEM: Guid = guid(
    0x43826D1E,
    0xE718,
    0x42EE,
    [0xBC, 0x55, 0xA1, 0xE2, 0x61, 0xC3, 0x7B, 0xFE],
);

const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
const E_POINTER: i32 = 0x8000_4003_u32 as i32;
const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
const E_UNEXPECTED: i32 = 0x8000_FFFF_u32 as i32;
const E_OUTOFMEMORY: i32 = 0x8007_000E_u32 as i32;
/// HRESULT_FROM_WIN32(ERROR_CANCELLED): what `Show` returns on cancel.
const CANCELLED: i32 = 0x8007_04C7_u32 as i32;

const FOS_PICKFOLDERS: u32 = 0x20;
const FOS_ALLOWMULTISELECT: u32 = 0x200;
/// SIGDN_FILESYSPATH.
const SIGDN_FILESYSPATH: u32 = 0x8005_8000;

/// How often `OnFileOk` may refuse before the dialog counts as cancelled.
const MAX_REFUSALS: u32 = 3;

#[repr(C)]
struct FilterSpec {
    name: *const u16,
    spec: *const u16,
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoTaskMemAlloc(n: usize) -> *mut c_void;
    fn CoTaskMemFree(p: *mut c_void);
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHCreateItemFromParsingName(
        path: *const u16,
        ctx: *mut c_void,
        iid: *const Guid,
        out: *mut *mut c_void,
    ) -> i32;
    fn SHCreateShellItemArrayFromIDLists(
        n: u32,
        ids: *const *const c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn ILCreateFromPathW(path: *const u16) -> *mut c_void;
    fn ILFree(p: *mut c_void);
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

/// # Safety
/// `p` is null or NUL-terminated.
unsafe fn text(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    // SAFETY: the function's contract; the cap stops an endless read.
    while n < super::ofn::MAX_READ && unsafe { p.add(n).read_unaligned() } != 0 {
        n += 1;
    }
    // SAFETY: n units were just read.
    String::from_utf16_lossy(unsafe { core::slice::from_raw_parts(p, n) })
}

/// Slot `i` of a COM object's vtable, as function type `F`.
///
/// # Safety
/// `obj` is a live COM object whose vtable has that slot with that signature.
unsafe fn slot<F: Copy>(obj: *mut c_void, i: usize) -> F {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    // SAFETY: the function's contract: a COM object starts with its vtable pointer.
    unsafe {
        let vt = obj.cast::<*const usize>().read();
        core::mem::transmute_copy::<usize, F>(&vt.add(i).read())
    }
}

/// # Safety
/// `obj` is a live COM object.
unsafe fn release(obj: *mut c_void) {
    // SAFETY: IUnknown::Release is slot 2 of every COM vtable.
    unsafe { slot::<unsafe extern "system" fn(*mut c_void) -> u32>(obj, 2)(obj) };
}

/// # Safety
/// `obj` is a live COM object.
unsafe fn add_ref(obj: *mut c_void) {
    // SAFETY: IUnknown::AddRef is slot 1 of every COM vtable.
    unsafe { slot::<unsafe extern "system" fn(*mut c_void) -> u32>(obj, 1)(obj) };
}

#[derive(Default)]
struct State {
    title: String,
    filters: Vec<Filter>,
    filter_index: u32,
    def_ext: String,
    file_name: String,
    initial_dir: String,
    options: u32,
    /// App code runs inside the dialog: Wine's Show, always.
    wine_only: bool,
    /// Our Show served; the results are ours.
    picked: Option<(String, Vec<String>)>,
    /// The filter of our pick (1-based; 0: Wine's object answers GetFileTypeIndex).
    picked_filter: u32,
    /// Advised sinks; each holds a reference.
    sinks: Vec<Sink>,
    next_cookie: u32,
    /// Wine's object has the sinks: handed over at its first Show (once: a second Show must not
    /// fire each event twice); from then on every Advise and Unadvise goes to Wine's object too.
    wine_has_sinks: bool,
}

struct Sink {
    /// Ours, given to the app.
    cookie: u32,
    obj: usize,
    /// The cookie Wine's object gave for it, once handed over.
    wine: Option<u32>,
}

/// `IFileDialog::Advise` (slot 7) on Wine's object: its cookie.
///
/// # Safety
/// `inner` is Wine's live dialog, `sink` a live IFileDialogEvents.
unsafe fn wine_advise(inner: *mut c_void, sink: usize) -> Option<u32> {
    let mut c = 0u32;
    // SAFETY: the function's contract.
    let hr = unsafe {
        slot::<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u32) -> i32>(inner, 7)(
            inner,
            sink as *mut c_void,
            &mut c,
        )
    };
    (hr == S_OK).then_some(c)
}

/// `IFileDialog::Unadvise` (slot 8) on Wine's object.
///
/// # Safety
/// `inner` is Wine's live dialog.
unsafe fn wine_unadvise(inner: *mut c_void, cookie: u32) {
    // SAFETY: the function's contract.
    unsafe { slot::<unsafe extern "system" fn(*mut c_void, u32) -> i32>(inner, 8)(inner, cookie) };
}

/// A GUID as the registry writes it: `{42F85136-DB7E-439C-85F1-E4075D135FC8}`.
fn guid_text(g: Guid) -> String {
    let Guid(a, b, c, e) = g;
    let tail: String = e[2..].iter().map(|x| format!("{x:02X}")).collect();
    format!(
        "{{{a:08X}-{b:04X}-{c:04X}-{:02X}{:02X}-{tail}}}",
        e[0], e[1]
    )
}

#[repr(C)]
struct Dialog {
    vtbl: *const usize,
    refs: AtomicU32,
    inner: *mut c_void,
    kind: Kind,
    state: Mutex<State>,
}

// SAFETY: the raw pointers are COM objects; COM's threading rules are the app's, and `state` has a lock.
unsafe impl Send for Dialog {}
// SAFETY: as above.
unsafe impl Sync for Dialog {}

fn lock(d: &Dialog) -> std::sync::MutexGuard<'_, State> {
    d.state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A stub that forwards slot `$i` to Wine's object, unchanged.
macro_rules! forward {
    ($name:ident, $i:literal, ($($a:ident: $t:ty),*)) => {
        unsafe extern "system" fn $name(this: *mut Dialog, $($a: $t),*) -> i32 {
            // SAFETY: COM's contract: `this` is live, and `inner` has the same interface.
            unsafe {
                let inner = (*this).inner;
                slot::<unsafe extern "system" fn(*mut c_void $(, $t)*) -> i32>(inner, $i)(inner $(, $a)*)
            }
        }
    };
}

forward!(get_folder, 13, (a: *mut *mut c_void));
forward!(get_current_selection, 14, (a: *mut *mut c_void));
forward!(set_ok_label, 18, (a: *const u16));
forward!(set_name_label, 19, (a: *const u16));
forward!(add_place, 21, (a: *mut c_void, b: u32));
forward!(close, 23, (a: i32));
forward!(set_client_guid, 24, (a: *const Guid));
forward!(clear_client_data, 25, ());
forward!(get_options, 10, (a: *mut u32));
forward!(get_selected_items, 28, (a: *mut *mut c_void));
forward!(set_properties, 28, (a: *mut c_void));
forward!(set_collected, 29, (a: *mut c_void, b: i32));
forward!(get_properties, 30, (a: *mut *mut c_void));
forward!(apply_properties, 31, (a: *mut c_void, b: *mut c_void, c: *mut c_void, d: *mut c_void));

unsafe extern "system" fn query_interface(
    this: *mut Dialog,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM's contract on the pointers, checked above.
    unsafe {
        let d = &*this;
        let id = iid.read_unaligned();
        let own = id == IID_UNKNOWN
            || id == IID_MODAL
            || id == IID_DIALOG
            || (d.kind == Kind::Open && id == IID_OPEN)
            || (d.kind == Kind::Save && id == IID_SAVE);
        if own {
            d.refs.fetch_add(1, Ordering::Relaxed);
            out.write(this.cast());
            return S_OK;
        }
        // Wine's other interfaces (customize, IFileDialog2, ...): app code may now shape the
        // dialog, so this object's dialog is Wine's.
        let hr = slot::<unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32>(
            d.inner, 0,
        )(d.inner, iid, out);
        if hr == S_OK {
            lock(d).wine_only = true;
            sys::note_wine_only(&format!("QueryInterface {}", guid_text(id)));
        }
        hr
    }
}

unsafe extern "system" fn dialog_add_ref(this: *mut Dialog) -> u32 {
    // SAFETY: COM's contract: `this` is live.
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn dialog_release(this: *mut Dialog) -> u32 {
    // SAFETY: COM's contract: `this` is live; the last reference frees it, once.
    unsafe {
        let left = (*this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let d = Box::from_raw(this);
            let sinks = core::mem::take(&mut lock(&d).sinks);
            for s in sinks {
                release(s.obj as *mut c_void);
            }
            release(d.inner);
        }
        left
    }
}

unsafe extern "system" fn set_file_types(
    this: *mut Dialog,
    n: u32,
    specs: *const FilterSpec,
) -> i32 {
    // SAFETY: COM's contract: `specs` holds `n` entries or is rejected by Wine's object below.
    unsafe {
        let d = &*this;
        let hr = slot::<unsafe extern "system" fn(*mut c_void, u32, *const FilterSpec) -> i32>(
            d.inner, 4,
        )(d.inner, n, specs);
        if hr == S_OK && !specs.is_null() {
            let mut filters = Vec::new();
            for i in 0..(n as usize).min(MAX_FILTERS) {
                let f = specs.add(i).read_unaligned();
                filters.push(Filter {
                    name: text(f.name),
                    patterns: super::ofn::split_patterns(&text(f.spec)),
                });
            }
            lock(d).filters = filters;
        }
        hr
    }
}

/// `GetFileTypeIndex`: after our pick, the filter it matched (apps choose the format by it).
unsafe extern "system" fn get_file_type_index(this: *mut Dialog, out: *mut u32) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: COM's contract: `this` is live; `out` is the caller's.
    unsafe {
        let d = &*this;
        let ours = {
            let st = lock(d);
            if st.picked.is_some() && st.picked_filter != 0 {
                Some(st.picked_filter)
            } else {
                None
            }
        };
        match ours {
            Some(i) => {
                out.write_unaligned(i);
                S_OK
            }
            None => slot::<unsafe extern "system" fn(*mut c_void, *mut u32) -> i32>(d.inner, 6)(
                d.inner, out,
            ),
        }
    }
}

unsafe extern "system" fn set_file_type_index(this: *mut Dialog, i: u32) -> i32 {
    // SAFETY: COM's contract: `this` is live.
    unsafe {
        let d = &*this;
        lock(d).filter_index = i;
        slot::<unsafe extern "system" fn(*mut c_void, u32) -> i32>(d.inner, 5)(d.inner, i)
    }
}

/// Sinks stay here: Wine's object fires nothing unless its own Show runs, and then it must have them,
/// so a Wine-only object hands them over at Show time and forwards every later Advise.
unsafe extern "system" fn advise(this: *mut Dialog, sink: *mut c_void, cookie: *mut u32) -> i32 {
    if sink.is_null() || cookie.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: COM's contract on both pointers, checked above; Wine's object is called with no
    // lock held.
    unsafe {
        let d = &*this;
        // one reference stored, one held while Wine's object gets it (an Unadvise on another
        // thread may drop the stored one meanwhile)
        add_ref(sink);
        add_ref(sink);
        let (c, forward) = {
            let mut s = lock(d);
            s.next_cookie = s.next_cookie.wrapping_add(1);
            let c = s.next_cookie;
            s.sinks.push(Sink {
                cookie: c,
                obj: sink as usize,
                wine: None,
            });
            (c, s.wine_has_sinks)
        };
        cookie.write(c);
        if forward && let Some(w) = wine_advise(d.inner, sink as usize) {
            let mut s = lock(d);
            match s.sinks.iter_mut().find(|k| k.cookie == c) {
                Some(k) => k.wine = Some(w),
                None => {
                    // unadvised meanwhile
                    drop(s);
                    wine_unadvise(d.inner, w);
                }
            }
        }
        release(sink);
        S_OK
    }
}

unsafe extern "system" fn unadvise(this: *mut Dialog, cookie: u32) -> i32 {
    // SAFETY: COM's contract: `this` is live; a stored sink holds a reference; Wine's object is
    // called with no lock held.
    unsafe {
        let d = &*this;
        let mut s = lock(d);
        let Some(i) = s.sinks.iter().position(|k| k.cookie == cookie) else {
            return E_INVALIDARG;
        };
        let sink = s.sinks.remove(i);
        drop(s);
        if let Some(w) = sink.wine {
            wine_unadvise(d.inner, w);
        }
        release(sink.obj as *mut c_void);
        S_OK
    }
}

unsafe extern "system" fn set_options(this: *mut Dialog, o: u32) -> i32 {
    // SAFETY: COM's contract: `this` is live.
    unsafe {
        let d = &*this;
        let hr = slot::<unsafe extern "system" fn(*mut c_void, u32) -> i32>(d.inner, 9)(d.inner, o);
        if hr == S_OK {
            lock(d).options = o;
        }
        hr
    }
}

/// An item's Windows path, the app's hint for the first folder.
///
/// # Safety
/// `item` is null or a live IShellItem.
unsafe fn item_path(item: *mut c_void) -> String {
    if item.is_null() {
        return String::new();
    }
    let mut p: *mut u16 = core::ptr::null_mut();
    // SAFETY: IShellItem::GetDisplayName is slot 5; the string is ours to free.
    unsafe {
        let hr = slot::<unsafe extern "system" fn(*mut c_void, u32, *mut *mut u16) -> i32>(item, 5)(
            item,
            SIGDN_FILESYSPATH,
            &mut p,
        );
        if hr != S_OK || p.is_null() {
            return String::new();
        }
        let s = text(p);
        CoTaskMemFree(p.cast());
        s
    }
}

unsafe extern "system" fn set_default_folder(this: *mut Dialog, item: *mut c_void) -> i32 {
    // SAFETY: COM's contract: `this` is live; item is null or live.
    unsafe {
        let d = &*this;
        let path = item_path(item);
        {
            let mut s = lock(d);
            if s.initial_dir.is_empty() {
                s.initial_dir = path;
            }
        }
        slot::<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>(d.inner, 11)(
            d.inner, item,
        )
    }
}

unsafe extern "system" fn set_folder(this: *mut Dialog, item: *mut c_void) -> i32 {
    // SAFETY: COM's contract: `this` is live; item is null or live.
    unsafe {
        let d = &*this;
        let path = item_path(item);
        lock(d).initial_dir = path;
        slot::<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>(d.inner, 12)(
            d.inner, item,
        )
    }
}

unsafe extern "system" fn set_file_name(this: *mut Dialog, name: *const u16) -> i32 {
    // SAFETY: COM's contract: `this` is live; name is null or NUL-terminated.
    unsafe {
        let d = &*this;
        lock(d).file_name = text(name);
        slot::<unsafe extern "system" fn(*mut c_void, *const u16) -> i32>(d.inner, 15)(
            d.inner, name,
        )
    }
}

unsafe extern "system" fn get_file_name(this: *mut Dialog, out: *mut *mut u16) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: COM's contract: `this` is live; the app frees the string with CoTaskMemFree.
    unsafe {
        let d = &*this;
        let name = lock(d)
            .picked
            .as_ref()
            .and_then(|(_, names)| names.first().cloned());
        let Some(name) = name else {
            return slot::<unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32>(
                d.inner, 16,
            )(d.inner, out);
        };
        let w = wide(&name);
        let p = CoTaskMemAlloc(w.len() * 2).cast::<u16>();
        if p.is_null() {
            return E_OUTOFMEMORY;
        }
        core::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
        out.write(p);
        S_OK
    }
}

unsafe extern "system" fn set_title(this: *mut Dialog, title: *const u16) -> i32 {
    // SAFETY: COM's contract: `this` is live; title is null or NUL-terminated.
    unsafe {
        let d = &*this;
        lock(d).title = text(title);
        slot::<unsafe extern "system" fn(*mut c_void, *const u16) -> i32>(d.inner, 17)(
            d.inner, title,
        )
    }
}

unsafe extern "system" fn set_default_extension(this: *mut Dialog, ext: *const u16) -> i32 {
    // SAFETY: COM's contract: `this` is live; ext is null or NUL-terminated.
    unsafe {
        let d = &*this;
        lock(d).def_ext = text(ext);
        slot::<unsafe extern "system" fn(*mut c_void, *const u16) -> i32>(d.inner, 22)(d.inner, ext)
    }
}

unsafe extern "system" fn set_filter(this: *mut Dialog, f: *mut c_void) -> i32 {
    // SAFETY: COM's contract: `this` is live.
    unsafe {
        let d = &*this;
        lock(d).wine_only = true;
        sys::note_wine_only("SetFilter");
        slot::<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>(d.inner, 26)(d.inner, f)
    }
}

unsafe extern "system" fn set_save_as_item(this: *mut Dialog, item: *mut c_void) -> i32 {
    // SAFETY: COM's contract: `this` is live.
    unsafe {
        let d = &*this;
        lock(d).wine_only = true;
        sys::note_wine_only("SetSaveAsItem");
        slot::<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>(d.inner, 27)(
            d.inner, item,
        )
    }
}

fn path_of(dir: &str, name: &str) -> Vec<u16> {
    wide(&format!("{}\\{name}", dir.trim_end_matches('\\')))
}

unsafe extern "system" fn get_result(this: *mut Dialog, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: COM's contract: `this` is live, `out` writable.
    unsafe {
        let d = &*this;
        let picked = lock(d).picked.clone();
        let Some((dir, names)) = picked else {
            return slot::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(
                d.inner, 20,
            )(d.inner, out);
        };
        let Some(first) = names.first() else {
            return E_UNEXPECTED;
        };
        let path = path_of(&dir, first);
        SHCreateItemFromParsingName(path.as_ptr(), core::ptr::null_mut(), &IID_SHELLITEM, out)
    }
}

unsafe extern "system" fn get_results(this: *mut Dialog, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM's contract: `this` is live, `out` writable; each id list is freed once.
    unsafe {
        let d = &*this;
        let picked = lock(d).picked.clone();
        let Some((dir, names)) = picked else {
            return slot::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(
                d.inner, 27,
            )(d.inner, out);
        };
        let ids: Vec<*const c_void> = names
            .iter()
            .take(MAX_PICKS)
            .map(|n| ILCreateFromPathW(path_of(&dir, n).as_ptr()).cast_const())
            .collect();
        let hr = if ids.iter().any(|p| p.is_null()) {
            E_UNEXPECTED
        } else {
            SHCreateShellItemArrayFromIDLists(ids.len() as u32, ids.as_ptr(), out)
        };
        for p in ids {
            if !p.is_null() {
                ILFree(p.cast_mut());
            }
        }
        hr
    }
}

/// `Show`: the panel, unless this dialog must be Wine's.
unsafe extern "system" fn show(this: *mut Dialog, owner: *mut c_void) -> i32 {
    // SAFETY: COM's contract: `this` is live throughout (the caller holds a reference).
    unsafe {
        let d = &*this;
        let wine = |d: &Dialog| -> i32 {
            // Wine's dialog fires the events: hand it the sinks, keeping the cookie Wine gives each
            // (not the app's) for a later Unadvise.
            // each held by a reference of its own while Wine's object gets it (an Unadvise
            // meanwhile drops only the stored one); AddRef is the one sink call made under the lock
            let sinks: Vec<(u32, usize)> = {
                let mut st = lock(d);
                if core::mem::replace(&mut st.wine_has_sinks, true) {
                    Vec::new()
                } else {
                    st.sinks
                        .iter()
                        .map(|k| {
                            add_ref(k.obj as *mut c_void);
                            (k.cookie, k.obj)
                        })
                        .collect()
                }
            };
            for (ours, obj) in sinks {
                if let Some(w) = wine_advise(d.inner, obj) {
                    let mut st = lock(d);
                    match st.sinks.iter_mut().find(|k| k.cookie == ours) {
                        Some(k) => k.wine = Some(w),
                        None => {
                            drop(st);
                            wine_unadvise(d.inner, w);
                        }
                    }
                }
                release(obj as *mut c_void);
            }
            slot::<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>(d.inner, 3)(
                d.inner, owner,
            )
        };
        let mut advised = false;
        let req = {
            let mut s = lock(d);
            s.picked = None;
            // an app with event sinks shapes or validates the dialog through them (OnFileOk,
            // OnFolderChanging, ...), which the Mac panel never raises: Wine's dialog, as for hooks
            if !s.sinks.is_empty() && !s.wine_only {
                s.wine_only = true;
                advised = true;
            }
            if s.wine_only || s.options & FOS_PICKFOLDERS != 0 || !sys::switched_on() {
                None
            } else {
                Some(Request {
                    kind: d.kind,
                    multi: d.kind == Kind::Open && s.options & FOS_ALLOWMULTISELECT != 0,
                    title: s.title.clone(),
                    app: sys::app_name(),
                    filters: s.filters.clone(),
                    filter_index: s.filter_index,
                    def_ext: s.def_ext.clone(),
                    default_name: if d.kind == Kind::Save {
                        super::ofn::default_name_of(&s.file_name)
                    } else {
                        String::new()
                    },
                    initial_dir: s.initial_dir.clone(),
                    ascii_names: false,
                    folders: false,
                })
            }
        };
        if advised {
            sys::note_wine_only("Advise");
        }
        let Some(req) = req else {
            return wine(d);
        };
        for _ in 0..MAX_REFUSALS {
            let id = sys::new_id();
            let mut m = sys::WinMailbox::new(owner);
            let out = flow::run(&mut m, &id, &req);
            drop(m);
            match out {
                Outcome::Wine => return wine(d),
                Outcome::Cancelled => return CANCELLED,
                Outcome::Picked { dir, names, filter } => {
                    {
                        let mut st = lock(d);
                        st.picked = Some((dir, names));
                        st.picked_filter = filter;
                    }
                    if file_ok(this) {
                        return S_OK;
                    }
                    lock(d).picked = None;
                }
            }
        }
        CANCELLED
    }
}

/// Fire `IFileDialogEvents::OnFileOk` (slot 3): false when a sink refuses the pick.
///
/// # Safety
/// `this` is live; each stored sink holds a reference.
unsafe fn file_ok(this: *mut Dialog) -> bool {
    // SAFETY: the function's contract.
    unsafe {
        let sinks: Vec<usize> = lock(&*this).sinks.iter().map(|k| k.obj).collect();
        for s in sinks {
            let sink = s as *mut c_void;
            add_ref(sink);
            let hr = slot::<unsafe extern "system" fn(*mut c_void, *mut Dialog) -> i32>(sink, 3)(
                sink, this,
            );
            release(sink);
            // S_FALSE is the documented refusal; E_NOTIMPL and other errors mean no opinion
            if hr == S_FALSE {
                return false;
            }
        }
        true
    }
}

macro_rules! slots {
    ($($f:expr),* $(,)?) => { [$($f as *const () as usize),*] };
}

/// Slots shared by both dialogs, in IFileDialog's order.
macro_rules! dialog_slots {
    ($($more:expr),* $(,)?) => {
        slots![
            query_interface, dialog_add_ref, dialog_release, show,
            set_file_types, set_file_type_index, get_file_type_index, advise, unadvise,
            set_options, get_options, set_default_folder, set_folder, get_folder,
            get_current_selection, set_file_name, get_file_name, set_title, set_ok_label,
            set_name_label, get_result, add_place, set_default_extension, close,
            set_client_guid, clear_client_data, set_filter, $($more),*
        ]
    };
}

struct Table<const N: usize>(std::sync::OnceLock<[usize; N]>);

static OPEN_VTBL: Table<29> = Table(std::sync::OnceLock::new());
static SAVE_VTBL: Table<32> = Table(std::sync::OnceLock::new());

fn vtable(kind: Kind) -> *const usize {
    match kind {
        Kind::Open => OPEN_VTBL
            .0
            .get_or_init(|| dialog_slots![get_results, get_selected_items])
            .as_ptr(),
        Kind::Save => SAVE_VTBL
            .0
            .get_or_init(|| {
                dialog_slots![
                    set_save_as_item,
                    set_properties,
                    set_collected,
                    get_properties,
                    apply_properties
                ]
            })
            .as_ptr(),
    }
}

/// The class factory: wraps Wine's.
#[repr(C)]
struct Factory {
    vtbl: *const usize,
    refs: AtomicU32,
    wine: *mut c_void,
    kind: Kind,
}

unsafe extern "system" fn factory_qi(
    this: *mut Factory,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM's contract on the pointers, checked above.
    unsafe {
        let id = iid.read_unaligned();
        if id == IID_UNKNOWN || id == IID_CLASSFACTORY {
            (*this).refs.fetch_add(1, Ordering::Relaxed);
            out.write(this.cast());
            return S_OK;
        }
        out.write(core::ptr::null_mut());
        E_NOINTERFACE
    }
}

unsafe extern "system" fn factory_add_ref(this: *mut Factory) -> u32 {
    // SAFETY: COM's contract: `this` is live.
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn factory_release(this: *mut Factory) -> u32 {
    // SAFETY: COM's contract: the last reference frees it, once.
    unsafe {
        let left = (*this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let f = Box::from_raw(this);
            release(f.wine);
        }
        left
    }
}

unsafe extern "system" fn factory_create(
    this: *mut Factory,
    outer: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM's contract on the pointers, checked above; `inner` is created with the interface
    // whose vtable this wrapper forwards to.
    unsafe {
        out.write(core::ptr::null_mut());
        let f = &*this;
        let want = if f.kind == Kind::Open {
            IID_OPEN
        } else {
            IID_SAVE
        };
        let mut inner: *mut c_void = core::ptr::null_mut();
        let hr = slot::<
            unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *const Guid,
                *mut *mut c_void,
            ) -> i32,
        >(f.wine, 3)(f.wine, outer, &want, &mut inner);
        if hr != S_OK || inner.is_null() {
            return if hr == S_OK { E_UNEXPECTED } else { hr };
        }
        let d = Box::into_raw(Box::new(Dialog {
            vtbl: vtable(f.kind),
            refs: AtomicU32::new(1),
            inner,
            kind: f.kind,
            state: Mutex::new(State::default()),
        }));
        let hr = query_interface(d, iid, out);
        dialog_release(d);
        hr
    }
}

unsafe extern "system" fn factory_lock(this: *mut Factory, lock: i32) -> i32 {
    // SAFETY: COM's contract: `this` is live; IClassFactory::LockServer is slot 4.
    unsafe {
        let w = (*this).wine;
        slot::<unsafe extern "system" fn(*mut c_void, i32) -> i32>(w, 4)(w, lock)
    }
}

static FACTORY_VTBL: std::sync::OnceLock<[usize; 5]> = std::sync::OnceLock::new();

/// `DllGetClassObject`: our factory for the two dialog classes while the switch is on; everything
/// else declines to Wine's export.
///
/// # Safety
/// DllGetClassObject's contract.
pub unsafe fn class_object(
    clsid: *const Guid,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Option<i32> {
    if clsid.is_null() || iid.is_null() || out.is_null() || !sys::switched_on() {
        return None;
    }
    // SAFETY: checked non-null; the contract says they are valid.
    let cls = unsafe { clsid.read_unaligned() };
    let kind = if cls == CLSID_OPEN {
        Kind::Open
    } else if cls == CLSID_SAVE {
        Kind::Save
    } else {
        return None;
    };
    let wine = super::COMDLG32.wine_proc("DllGetClassObject")?;
    // SAFETY: Wine's export of that name and signature; asks for the class factory we wrap.
    unsafe {
        let f: unsafe extern "system" fn(*const Guid, *const Guid, *mut *mut c_void) -> i32 =
            core::mem::transmute::<usize, _>(wine);
        let mut inner: *mut c_void = core::ptr::null_mut();
        if f(clsid, &IID_CLASSFACTORY, &mut inner) != S_OK || inner.is_null() {
            return None;
        }
        let vtbl = FACTORY_VTBL.get_or_init(|| {
            slots![
                factory_qi,
                factory_add_ref,
                factory_release,
                factory_create,
                factory_lock
            ]
        });
        let fac = Box::into_raw(Box::new(Factory {
            vtbl: vtbl.as_ptr(),
            refs: AtomicU32::new(1),
            wine: inner,
            kind,
        }));
        let hr = factory_qi(fac, iid, out);
        factory_release(fac);
        Some(hr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wine's dialog as far as the wrapper calls it: Show and Advise/Unadvise, recorded.
    #[repr(C)]
    struct FakeWine {
        vtbl: *const usize,
        refs: AtomicU32,
        advised: Mutex<Vec<(usize, u32)>>,
        unadvised: Mutex<Vec<u32>>,
        shows: AtomicU32,
    }

    unsafe extern "system" fn w_qi(_: *mut FakeWine, _: *const Guid, out: *mut *mut c_void) -> i32 {
        // SAFETY: the caller's out pointer.
        unsafe { out.write(core::ptr::null_mut()) };
        E_NOINTERFACE
    }
    unsafe extern "system" fn w_add_ref(this: *mut FakeWine) -> u32 {
        // SAFETY: live while the test holds it.
        unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
    }
    unsafe extern "system" fn w_release(this: *mut FakeWine) -> u32 {
        // SAFETY: as above; the test frees it.
        unsafe { (*this).refs.fetch_sub(1, Ordering::Relaxed) - 1 }
    }
    unsafe extern "system" fn w_show(this: *mut FakeWine, _: *mut c_void) -> i32 {
        // SAFETY: as above.
        unsafe { (*this).shows.fetch_add(1, Ordering::Relaxed) };
        CANCELLED
    }
    unsafe extern "system" fn w_advise(this: *mut FakeWine, sink: *mut c_void, c: *mut u32) -> i32 {
        // SAFETY: as above; c is the wrapper's out pointer.
        unsafe {
            let mut a = (*this).advised.lock().unwrap();
            let cookie = 100 + a.len() as u32;
            a.push((sink as usize, cookie));
            c.write(cookie);
        }
        S_OK
    }
    unsafe extern "system" fn w_unadvise(this: *mut FakeWine, c: u32) -> i32 {
        // SAFETY: as above.
        unsafe { (*this).unadvised.lock().unwrap().push(c) };
        S_OK
    }
    unsafe extern "system" fn w_none() -> i32 {
        E_UNEXPECTED
    }

    /// An IFileDialogEvents with only IUnknown: its reference count.
    #[repr(C)]
    struct FakeSink {
        vtbl: *const usize,
        refs: AtomicU32,
    }

    unsafe extern "system" fn s_add_ref(this: *mut FakeSink) -> u32 {
        // SAFETY: live while the test holds it.
        unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
    }
    unsafe extern "system" fn s_release(this: *mut FakeSink) -> u32 {
        // SAFETY: as above.
        unsafe { (*this).refs.fetch_sub(1, Ordering::Relaxed) - 1 }
    }

    #[test]
    fn advise_and_unadvise_reach_wines_object_after_the_hand_over() {
        let wvt = slots![
            w_qi, w_add_ref, w_release, w_show, w_none, w_none, w_none, w_advise, w_unadvise
        ];
        let wine = Box::into_raw(Box::new(FakeWine {
            vtbl: wvt.as_ptr(),
            refs: AtomicU32::new(1),
            advised: Mutex::new(Vec::new()),
            unadvised: Mutex::new(Vec::new()),
            shows: AtomicU32::new(0),
        }));
        let svt = slots![w_none, s_add_ref, s_release];
        let s1 = Box::into_raw(Box::new(FakeSink {
            vtbl: svt.as_ptr(),
            refs: AtomicU32::new(1),
        }));
        let s2 = Box::into_raw(Box::new(FakeSink {
            vtbl: svt.as_ptr(),
            refs: AtomicU32::new(1),
        }));
        let d = Box::into_raw(Box::new(Dialog {
            vtbl: vtable(Kind::Open),
            refs: AtomicU32::new(1),
            inner: wine.cast(),
            kind: Kind::Open,
            state: Mutex::new(State::default()),
        }));
        // SAFETY: all objects above are live until freed at the end of the test.
        unsafe {
            let (mut c1, mut c2) = (0u32, 0u32);
            assert_eq!(advise(d, s1.cast(), &mut c1), S_OK);
            assert!(
                (*wine).advised.lock().unwrap().is_empty(),
                "kept until Wine's Show"
            );
            assert_eq!(show(d, core::ptr::null_mut()), CANCELLED);
            assert_eq!(
                (*wine).shows.load(Ordering::Relaxed),
                1,
                "advised: Wine's dialog"
            );
            assert_eq!(*(*wine).advised.lock().unwrap(), [(s1 as usize, 100)]);
            assert_eq!(advise(d, s2.cast(), &mut c2), S_OK);
            assert_eq!(
                (*wine).advised.lock().unwrap().len(),
                2,
                "a later Advise goes to Wine"
            );
            assert_ne!(c2, 101, "the app gets our cookie");
            assert_eq!(unadvise(d, c1), S_OK);
            assert_eq!(
                *(*wine).unadvised.lock().unwrap(),
                [100],
                "under Wine's cookie"
            );
            assert_eq!(unadvise(d, c1), E_INVALIDARG);
            show(d, core::ptr::null_mut());
            assert_eq!((*wine).advised.lock().unwrap().len(), 2, "handed over once");
            assert_eq!((*s1).refs.load(Ordering::Relaxed), 1);
            assert_eq!((*s2).refs.load(Ordering::Relaxed), 2);
            dialog_release(d);
            assert_eq!(
                (*s2).refs.load(Ordering::Relaxed),
                1,
                "released with the dialog"
            );
            assert_eq!((*wine).refs.load(Ordering::Relaxed), 0);
            drop((Box::from_raw(wine), Box::from_raw(s1), Box::from_raw(s2)));
        }
    }

    #[test]
    fn interface_ids_are_written_as_the_registry_does() {
        assert_eq!(
            guid_text(IID_DIALOG),
            "{42F85136-DB7E-439C-85F1-E4075D135FC8}"
        );
        assert_eq!(
            guid_text(IID_UNKNOWN),
            "{00000000-0000-0000-C000-000000000046}"
        );
    }
}
