//! ID3DInclude plumbing for the compile family: where includes come from ([`Source`]: the app's
//! ID3DInclude, D3D_COMPILE_STANDARD_FILE_INCLUDE's files, or none), the [`Recorder`] the backend
//! gets in their place (it forwards every call and records the Open/Close sequence for the
//! manifest), and [`replay`], which plays a recorded sequence through the source again and checks
//! every file's hash.

use crate::cache::key::{Event, Open, Parent, sha256};
use core::ffi::{c_char, c_void};

const E_FAIL: i32 = 0x8000_4005_u32 as i32;

/// ID3DInclude's vtable (no IUnknown).
#[repr(C)]
pub struct IncludeVtbl {
    pub open: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const c_char,
        *const c_void,
        *mut *const c_void,
        *mut u32,
    ) -> i32,
    pub close: unsafe extern "system" fn(*mut c_void, *const c_void) -> i32,
}

/// Where `#include` files come from. `open` returns the file's data pointer and size, valid
/// until `close` of that pointer.
pub trait Source {
    fn open(
        &mut self,
        ty: u32,
        name: &[u8],
        parent: *const c_void,
    ) -> Result<(*const c_void, u32), i32>;
    fn close(&mut self, data: *const c_void);
}

/// No include handler: every Open fails.
pub struct NoSource;

impl Source for NoSource {
    fn open(&mut self, _: u32, _: &[u8], _: *const c_void) -> Result<(*const c_void, u32), i32> {
        Err(E_FAIL)
    }
    fn close(&mut self, _: *const c_void) {}
}

/// An app's ID3DInclude.
pub struct AppSource(pub *mut *const IncludeVtbl);

#[allow(
    clippy::not_unsafe_ptr_arg_deref,
    reason = "parent and data are the app's own tokens, passed back to its ID3DInclude"
)]
impl Source for AppSource {
    fn open(
        &mut self,
        ty: u32,
        name: &[u8],
        parent: *const c_void,
    ) -> Result<(*const c_void, u32), i32> {
        let mut cname = name.to_vec();
        cname.push(0);
        let mut data: *const c_void = core::ptr::null();
        let mut bytes = 0u32;
        // SAFETY: the app's live ID3DInclude (the export's contract); out pointers are locals.
        let hr = unsafe {
            ((**self.0).open)(
                self.0.cast(),
                ty,
                cname.as_ptr().cast(),
                parent,
                &raw mut data,
                &raw mut bytes,
            )
        };
        if hr < 0 {
            return Err(hr);
        }
        if data.is_null() && bytes != 0 {
            return Err(E_FAIL);
        }
        Ok((data, bytes))
    }

    fn close(&mut self, data: *const c_void) {
        // SAFETY: the app's live ID3DInclude; `data` came from its Open.
        unsafe { ((**self.0).close)(self.0.cast(), data) };
    }
}

/// D3D_COMPILE_STANDARD_FILE_INCLUDE: files relative to the main source's directory (B19's rule,
/// preprocess::FileIncludes). Names must be ASCII (the caller checks the source name; this
/// refuses an include name that is not).
pub struct FileSource {
    pub base: std::path::PathBuf,
    open: Vec<Box<[u8]>>,
}

impl FileSource {
    #[must_use]
    pub fn new(base: std::path::PathBuf) -> Self {
        Self {
            base,
            open: Vec::new(),
        }
    }
}

impl Source for FileSource {
    fn open(&mut self, _: u32, name: &[u8], _: *const c_void) -> Result<(*const c_void, u32), i32> {
        if !name.is_ascii() {
            return Err(E_FAIL);
        }
        let n = std::path::PathBuf::from(String::from_utf8_lossy(name).into_owned());
        let p = if n.is_absolute() {
            n
        } else {
            self.base.join(n)
        };
        let md = std::fs::metadata(&p).map_err(|e| crate::api::io_hresult(&e))?;
        if md.len() > crate::cache::store::MAX_PAYLOAD {
            return Err(E_FAIL);
        }
        let b = std::fs::read(p).map_err(|e| crate::api::io_hresult(&e))?;
        let len = u32::try_from(b.len()).map_err(|_| E_FAIL)?;
        let b = b.into_boxed_slice();
        let ptr = if b.is_empty() {
            core::ptr::null()
        } else {
            b.as_ptr().cast()
        };
        self.open.push(b);
        Ok((ptr, len))
    }

    fn close(&mut self, data: *const c_void) {
        if data.is_null() {
            if let Some(i) = self.open.iter().rposition(|b| b.is_empty()) {
                self.open.swap_remove(i);
            }
            return;
        }
        if let Some(i) = self.open.iter().rposition(|b| b.as_ptr().cast() == data) {
            self.open.swap_remove(i);
        }
    }
}

/// # Safety
/// `data` is null with `len` 0, or points to `len` readable bytes.
unsafe fn bytes<'a>(data: *const c_void, len: u32) -> &'a [u8] {
    if data.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: by contract.
    unsafe { core::slice::from_raw_parts(data.cast::<u8>(), len as usize) }
}

/// The ID3DInclude the backend gets: forwards to the source and records what it was asked.
#[repr(C)]
pub struct Recorder<'s> {
    vtbl: &'static IncludeVtbl,
    src: &'s mut dyn Source,
    main: *const c_void,
    pub events: Vec<Event>,
    /// Data pointer per Open (index = the Open's number) and whether it is still open.
    ptrs: Vec<(*const c_void, bool)>,
    /// False once anything happened that a replay could not reproduce.
    pub ok: bool,
}

static RECORDER_VTBL: IncludeVtbl = IncludeVtbl {
    open: rec_open,
    close: rec_close,
};

impl<'s> Recorder<'s> {
    pub fn new(src: &'s mut dyn Source, main: *const c_void) -> Self {
        Self {
            vtbl: &RECORDER_VTBL,
            src,
            main,
            events: Vec::new(),
            ptrs: Vec::new(),
            ok: true,
        }
    }

    /// The COM pointer to give the backend (valid while `self` is neither moved nor dropped).
    pub fn as_include(&mut self) -> *mut c_void {
        core::ptr::from_mut(self).cast()
    }

    fn parent(&self, p: *const c_void) -> Option<Parent> {
        if p.is_null() {
            return Some(Parent::Null);
        }
        if let Some(i) = self.ptrs.iter().rposition(|&(q, open)| open && q == p) {
            return u32::try_from(i).ok().map(Parent::Open);
        }
        (p == self.main).then_some(Parent::Main)
    }

    /// Closes what the backend left open (it should not), so the source sees every Close.
    pub fn finish(&mut self) {
        for i in (0..self.ptrs.len()).rev() {
            if self.ptrs[i].1 {
                self.ptrs[i].1 = false;
                self.ok = false;
                self.src.close(self.ptrs[i].0);
            }
        }
    }
}

unsafe extern "system" fn rec_open(
    this: *mut c_void,
    ty: u32,
    name: *const c_char,
    parent: *const c_void,
    out: *mut *const c_void,
    out_len: *mut u32,
) -> i32 {
    // SAFETY: `this` is the Recorder whose as_include the backend got, alive for the call.
    let r = unsafe { &mut *this.cast::<Recorder<'_>>() };
    if name.is_null() || out.is_null() || out_len.is_null() {
        r.ok = false;
        return E_FAIL;
    }
    // SAFETY: a C string from the backend.
    let n = unsafe { core::ffi::CStr::from_ptr(name) }
        .to_bytes()
        .to_vec();
    let par = r.parent(parent);
    if n.len() > crate::cache::store::MAX_NAME
        || r.events.len() + 2 > crate::cache::store::MAX_EVENTS
    {
        r.ok = false;
    }
    match r.src.open(ty, &n, parent) {
        Ok((data, len)) => {
            match par {
                Some(parent) => {
                    // SAFETY: Open's contract: `len` bytes at `data` until Close.
                    let hash = sha256(unsafe { bytes(data, len) });
                    r.events.push(Event::Open(Open {
                        ty,
                        name: n,
                        parent,
                        len: u64::from(len),
                        hash,
                    }));
                }
                None => r.ok = false,
            }
            r.ptrs.push((data, true));
            // SAFETY: out pointers checked non-null; the backend's.
            unsafe {
                *out = data;
                *out_len = len;
            }
            0
        }
        Err(hr) => {
            r.ok = false;
            hr
        }
    }
}

unsafe extern "system" fn rec_close(this: *mut c_void, data: *const c_void) -> i32 {
    // SAFETY: as rec_open.
    let r = unsafe { &mut *this.cast::<Recorder<'_>>() };
    match r.ptrs.iter().rposition(|&(q, open)| open && q == data) {
        Some(i) => {
            r.ptrs[i].1 = false;
            match u32::try_from(i) {
                Ok(i) => r.events.push(Event::Close(i)),
                Err(_) => r.ok = false,
            }
            r.src.close(data);
        }
        None => {
            r.ok = false;
            r.src.close(data);
        }
    }
    0
}

/// Plays `events` through `src` again (the same Opens with the same parents, the Closes at the
/// same points) and checks each file's length and hash; true when all match. Every file opened
/// is closed, on a mismatch too.
pub fn replay(src: &mut dyn Source, main: *const c_void, events: &[Event]) -> bool {
    let mut ptrs: Vec<(*const c_void, bool)> = Vec::new();
    let mut ok = true;
    for e in events {
        match e {
            Event::Open(o) => {
                let parent = match o.parent {
                    Parent::Null => core::ptr::null(),
                    Parent::Main => main,
                    Parent::Open(i) => match ptrs.get(i as usize) {
                        Some(&(p, true)) => p,
                        _ => {
                            ok = false;
                            break;
                        }
                    },
                };
                let Ok((data, len)) = src.open(o.ty, &o.name, parent) else {
                    ok = false;
                    break;
                };
                ptrs.push((data, true));
                // SAFETY: Open's contract.
                if u64::from(len) != o.len || sha256(unsafe { bytes(data, len) }) != o.hash {
                    ok = false;
                    break;
                }
            }
            Event::Close(i) => match ptrs.get_mut(*i as usize) {
                Some(slot) if slot.1 => {
                    slot.1 = false;
                    src.close(slot.0);
                }
                _ => {
                    ok = false;
                    break;
                }
            },
        }
    }
    for &(p, open) in ptrs.iter().rev() {
        if open {
            src.close(p);
        }
    }
    ok
}
