// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - programs/explorer/desktop.c
//   Copyright 2006 Alexandre Julliard
//   Copyright 2013 Hans Leidekker for CodeWeavers
//! The ShellWindows COM server (`CLSID_ShellWindows`, a local server Wine's explorer
//! registers from its desktop process): the list of open shell windows that apps query
//! through `SHDocVw.ShellWindows`. ImageGlass 10 creates it at start (to follow an Explorer
//! window's sort order) and stopped with an unhandled COMException (REGDB_E_CLASSNOTREG)
//! while vmmate-desktop did not serve it (app-v5, 2026-10-29).
//!
//! An environment has no Explorer windows, so the list is empty: `Count` is 0, `Item` finds
//! nothing (S_FALSE, as Windows answers an index past the end), `_NewEnum` enumerates
//! nothing, `FindWindowSW` finds the desktop window (with `VMMATE_SHELLWIN_DESKTOP=1` also the
//! desktop's browser object for SWFO_NEEDDISPATCH: shellwin/com/desktop.rs). `Register`/`Revoke`/`OnNavigate`
//! keep what a caller registers (hwnd, class, location) as Wine's explorer does (bounded:
//! MAX_WINDOWS entries, MAX_PIDL bytes per location), and `FindWindowSW` finds those by class
//! and location (S_OK with the hwnd and no object unless SWFO_NEEDDISPATCH asks for one). Wine's explorer answered `Count`,
//! `Item` and `_NewEnum` with E_NOTIMPL, which .NET turns into an exception too.
//!
//! The server runs on demand (app-v7): the controller registers `explorer.exe /shellwindows`
//! as the class's LocalServer32, so COM (RpcSs) starts a process of this program, which only
//! serves the class, when an app first asks for it; a desktop no longer registers it at start
//! (that made combase start RpcSs on every desktop: about +19 ms to the first window).
//! Without that entry (an older controller, or `VMMATE_SHELLWINDOWS=eager` in the controller's
//! environment) the desktop registers the class at its start as before.
//!
//! COM starts on a thread of its own (the desktop's start and its message loop never wait
//! for it), in the multithreaded apartment, so calls arrive
//! on RPC threads and nothing needs this thread's messages. ole32 and oleaut32 load there,
//! through `LoadLibrary`: a desktop process that nobody asks for shell windows pays one
//! thread and the two DLLs, not a slower start. IDispatch goes through the registered type
//! library (`SHDocVw` 1.1, ieframe's), as Wine's does; without it only vtable calls work.

/// One registered shell window (what `Register` and `OnNavigate` give).
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub cookie: i32,
    pub hwnd: i32,
    pub class: i32,
    /// The location (an ITEMIDLIST's bytes) the window shows, once `OnNavigate` gave one.
    pub pidl: Option<Vec<u8>>,
}

/// At most this many registered windows: any process of the environment may call `Register`,
/// so the list (and each location below) is bounded; past it `Register` fails.
pub const MAX_WINDOWS: usize = 4096;
/// The largest location (ITEMIDLIST) `OnNavigate` keeps, in bytes.
pub const MAX_PIDL: usize = 64 << 10;

/// The shell window list (platform-independent: tested on the build machine).
#[derive(Debug, Default)]
pub struct Windows {
    list: Vec<Window>,
    next: i32,
}

impl Windows {
    /// The new window's cookie, or None when the list is full (MAX_WINDOWS).
    pub fn register(&mut self, hwnd: i32, class: i32) -> Option<i32> {
        if self.list.len() >= MAX_WINDOWS {
            return None;
        }
        self.next = self.next.wrapping_add(1).max(1);
        self.list.push(Window {
            cookie: self.next,
            hwnd,
            class,
            pidl: None,
        });
        Some(self.next)
    }

    /// Whether the cookie was registered (S_OK) or not (S_FALSE).
    pub fn revoke(&mut self, cookie: i32) -> bool {
        let n = self.list.len();
        self.list.retain(|w| w.cookie != cookie);
        self.list.len() != n
    }

    /// Whether the cookie was registered and the location (at most MAX_PIDL bytes) kept.
    pub fn navigate(&mut self, cookie: i32, pidl: &[u8]) -> bool {
        if pidl.len() > MAX_PIDL {
            return false;
        }
        match self.list.iter_mut().find(|w| w.cookie == cookie) {
            Some(w) => {
                w.pidl = Some(pidl.to_vec());
                true
            }
            None => false,
        }
    }

    /// The hwnd of the first window of `class` showing `pidl` (compared up to the list's
    /// terminating zero-length item, as ILIsEqual compares).
    pub fn find(&self, class: i32, pidl: &[u8]) -> Option<i32> {
        let want = pidl_bytes(pidl);
        self.list
            .iter()
            .find(|w| w.class == class && w.pidl.as_deref().map(pidl_bytes) == Some(want))
            .map(|w| w.hwnd)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.list.len()
    }
}

/// An ITEMIDLIST's items up to (not including) its terminating zero `cb`; a malformed list
/// is taken as it is.
pub fn pidl_bytes(p: &[u8]) -> &[u8] {
    let mut at = 0usize;
    while at + 2 <= p.len() {
        let cb = u16::from_le_bytes([p[at], p[at + 1]]) as usize;
        if cb == 0 {
            return &p[..at];
        }
        if cb < 2 || at + cb > p.len() {
            return p;
        }
        at += cb;
    }
    p
}

/// The desktop entry's switch (`VMMATE_SHELLWIN_DESKTOP`, on unless `0` since the all-on build;
/// shellwin/com/desktop.rs): on, `FindWindowSW(SWC_DESKTOP, SWFO_NEEDDISPATCH)` hands out the
/// desktop's browser object; off, it answers S_FALSE as before.
pub fn desktop_entry_switch(vmmate: Option<&str>) -> bool {
    vmmate != Some("0")
}

/// SWFO_NEEDDISPATCH: the caller wants the window's object, not only its hwnd.
pub const NEED_DISPATCH: i32 = 1;

/// What `FindWindowSW` answers for `SWC_DESKTOP` (the desktop window is always the real one,
/// whatever a caller registered as SWC_DESKTOP, as on Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopFind {
    /// S_OK, the desktop window, no object (SWFO_NEEDDISPATCH not set).
    Window,
    /// S_OK, the desktop window and the desktop's browser object (the switch on).
    Browser,
    /// S_FALSE with the desktop window written and no object (the switch off: the answer before
    /// the desktop entry existed).
    NoBrowser,
}

pub fn desktop_find(options: i32, entry: bool) -> DesktopFind {
    match (options & NEED_DISPATCH != 0, entry) {
        (false, _) => DesktopFind::Window,
        (true, true) => DesktopFind::Browser,
        (true, false) => DesktopFind::NoBrowser,
    }
}

/// SID_STopLevelBrowser.
pub const SID_TOP_LEVEL_BROWSER: u128 = 0x4c96be40_915c_11cf_99d3_00aa004ae837;
/// SID_SShellBrowser (IID_IShellBrowser's value).
pub const SID_SHELL_BROWSER: u128 = 0x000214e2_0000_0000_c000_000000000046;

/// Whether the desktop browser's `IServiceProvider::QueryService` answers service `sid` with its
/// shell browser (which then answers the interface); any other service is E_NOINTERFACE.
pub fn browser_service(sid: u128) -> bool {
    sid == SID_TOP_LEVEL_BROWSER || sid == SID_SHELL_BROWSER
}

/// The life of an on-demand server (`explorer.exe /shellwindows`), CoAddRefServerProcess /
/// CoReleaseServerProcess style: the objects it handed out and LockServer(TRUE) calls hold it;
/// once nothing has held it for `IDLE_EXIT` it stops taking activations (CreateInstance answers
/// CO_E_SERVER_STOPPING, so COM starts a new server for the next app) and exits. A server that
/// stayed would keep the environment's wineserver, and so the environment, alive after its last
/// app exited (review app-v7 M3).
///
/// Pinned (once it handed out the desktop's view): shell32's objects an app reaches through the
/// view (the folder view's automation object, IShellDispatch) hold nothing of ours, so the server
/// no longer goes idle; it has made itself a Wine system process and leaves when the
/// environment's last app process does (com::pin_for_environment).
#[derive(Debug)]
pub struct Life {
    refs: u32,
    idle_since: Option<std::time::Instant>,
    stopping: bool,
    pinned: bool,
}

/// How long an on-demand server waits with nothing held before it exits (also the wait for the
/// first activation after its start).
pub const IDLE_EXIT: std::time::Duration = std::time::Duration::from_secs(10);

impl Life {
    pub const fn new() -> Self {
        Self {
            refs: 0,
            idle_since: None,
            stopping: false,
            pinned: false,
        }
    }

    /// Never idle from now on (sticky).
    pub fn pin(&mut self) {
        self.pinned = true;
    }

    pub fn pinned(&self) -> bool {
        self.pinned
    }

    /// Starts the idle clock (the server registered its class object at `now`).
    pub fn start(&mut self, now: std::time::Instant) {
        if self.refs == 0 && self.idle_since.is_none() {
            self.idle_since = Some(now);
        }
    }

    /// A hold (an object or a server lock); false once the server is stopping.
    pub fn acquire(&mut self) -> bool {
        if self.stopping {
            return false;
        }
        self.refs += 1;
        self.idle_since = None;
        true
    }

    pub fn release(&mut self, now: std::time::Instant) {
        self.refs = self.refs.saturating_sub(1);
        if self.refs == 0 {
            self.idle_since = Some(now);
        }
    }

    /// Whether nothing has held the server for `idle` (no state change: the server revokes its
    /// class object first, then [`Life::stop_if_free`]).
    pub fn is_idle(&self, now: std::time::Instant, idle: std::time::Duration) -> bool {
        !self.pinned
            && self.refs == 0
            && self
                .idle_since
                .is_some_and(|t| now.saturating_duration_since(t) >= idle)
    }

    /// After the class object is revoked: stops (sticky, no activation is taken after it) when
    /// nothing holds the server. An activation that came in before the revoke keeps it until
    /// its holds go; none can come after it (COM starts a new server), CoReleaseServerProcess
    /// order: class objects suspended first, then the server stops.
    pub fn stop_if_free(&mut self) -> bool {
        if self.refs == 0 && !self.pinned {
            self.stopping = true;
        }
        self.stopping
    }
}

impl Default for Life {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
pub use com::{serve_on_demand, start};

#[cfg(windows)]
mod com {
    use super::{IDLE_EXIT, Life, Windows};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;
    use windows_core::IUnknownImpl;

    use windows::Win32::Foundation::{
        E_INVALIDARG, E_NOTIMPL, E_POINTER, HWND, S_FALSE, S_OK, VARIANT_BOOL,
    };
    use windows::Win32::System::Com::{
        DISPATCH_FLAGS, DISPPARAMS, EXCEPINFO, IClassFactory, IClassFactory_Impl, IDispatch,
        IDispatch_Impl, ITypeInfo, ITypeLib,
    };
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Ole::{IEnumVARIANT, IEnumVARIANT_Impl, IEnumVARIANT_Vtbl};
    use windows::Win32::System::Variant::{VARIANT, VT_ARRAY, VT_UI1};
    use windows::Win32::UI::Shell::{
        IShellWindows, IShellWindows_Impl, IShellWindows_Vtbl, SWC_DESKTOP, SWFO_NEEDDISPATCH,
        ShellWindowFindWindowOptions, ShellWindowTypeConstants,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow;
    use windows::core::{
        BOOL, GUID, HRESULT, IUnknown, Interface, PCSTR, PCWSTR, Ref, Result, implement,
    };

    // ------------------------------------------------------------ null out-pointer guards
    //
    // windows-rs maps a method's last [out, retval] pointer to a `Result<T>` return and writes
    // it on success without a null check (the implementation never sees the pointer), so an
    // app passing null would fault inside the generated shim. Each such slot of our (static,
    // per object type) vtables gets a wrapper that answers null with the API's error and
    // otherwise calls the original (crates/vmmate-d3d `retval_guards` does the same).

    /// Puts each `(vtable offset, wrapper, saved original)` into the interface's vtable, once:
    /// a slot whose original is already saved was patched for this object type before.
    fn patch_slots(iface: *mut c_void, slots: &[(usize, usize, &AtomicUsize)]) {
        use windows::Win32::System::Memory::{
            PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect,
        };
        static LOCK: Mutex<()> = Mutex::new(());
        let Ok(_g) = LOCK.lock() else { return };
        // SAFETY: the interface pointer's first word is its (static, ours) vtable; each slot
        // gets a function of the same signature that calls the saved original.
        unsafe {
            let vtbl = *(iface as *const *mut u8);
            for &(off, new, orig) in slots {
                if orig.load(Ordering::Acquire) != 0 {
                    continue;
                }
                let slot = vtbl.add(off) as *mut usize;
                let mut old = PAGE_PROTECTION_FLAGS(0);
                if VirtualProtect(
                    slot as *const c_void,
                    size_of::<usize>(),
                    PAGE_READWRITE,
                    &mut old,
                )
                .is_err()
                {
                    continue;
                }
                // the original first (Release), then the slot: a call on another thread
                // finds its original through `saved_slot`
                orig.store(*slot, Ordering::Release);
                AtomicUsize::from_ptr(slot).store(new, Ordering::Release);
                let mut tmp = PAGE_PROTECTION_FLAGS(0);
                let _ = VirtualProtect(slot as *const c_void, size_of::<usize>(), old, &mut tmp);
            }
        }
    }

    /// The original a patched slot saved (stored before the slot, never cleared).
    fn saved_slot(orig: &AtomicUsize) -> usize {
        loop {
            let v = orig.load(Ordering::Acquire);
            if v != 0 {
                return v;
            }
            std::hint::spin_loop();
        }
    }

    /// A wrapper for a vtable slot whose last argument is an out pointer: null gets `$err`.
    macro_rules! out_guard {
        ($name:ident, $orig:ident, $err:expr, ($($a:ident: $t:ty),*), $out:ident: $ot:ty) => {
            static $orig: AtomicUsize = AtomicUsize::new(0);
            unsafe extern "system" fn $name(this: *mut c_void, $($a: $t,)* $out: $ot) -> HRESULT {
                if $out.is_null() {
                    return $err;
                }
                type F = unsafe extern "system" fn(*mut c_void, $($t,)* $ot) -> HRESULT;
                // SAFETY: the slot's original (same signature), saved before this was installed.
                unsafe { std::mem::transmute::<usize, F>(saved_slot(&$orig))(this, $($a,)* $out) }
            }
        };
    }
    // StdDispatch (oleaut32) answers E_INVALIDARG for a null count / type info; the
    // collection's own methods E_POINTER (Wine's shdocvw / explorer).
    out_guard!(g_type_info_count, O_TYPE_INFO_COUNT, E_INVALIDARG, (), out: *mut u32);
    out_guard!(g_type_info, O_TYPE_INFO, E_INVALIDARG, (a: u32, b: u32), out: *mut *mut c_void);
    out_guard!(g_count, O_COUNT, E_POINTER, (), out: *mut i32);
    out_guard!(g_new_enum, O_NEW_ENUM, E_POINTER, (), out: *mut *mut c_void);
    out_guard!(
        g_register,
        O_REGISTER,
        E_POINTER,
        (a: *mut c_void, b: i32, c: ShellWindowTypeConstants),
        out: *mut i32
    );
    out_guard!(g_clone, O_CLONE, E_POINTER, (), out: *mut *mut c_void);

    /// Installs the guards of [`ShellWindows`]' vtable (once per process).
    fn guard_shell_windows(i: &IShellWindows) {
        use std::mem::offset_of;
        patch_slots(
            i.as_raw(),
            &[
                (
                    offset_of!(IShellWindows_Vtbl, base__.GetTypeInfoCount),
                    g_type_info_count as *const () as usize,
                    &O_TYPE_INFO_COUNT,
                ),
                (
                    offset_of!(IShellWindows_Vtbl, base__.GetTypeInfo),
                    g_type_info as *const () as usize,
                    &O_TYPE_INFO,
                ),
                (
                    offset_of!(IShellWindows_Vtbl, Count),
                    g_count as *const () as usize,
                    &O_COUNT,
                ),
                (
                    offset_of!(IShellWindows_Vtbl, _NewEnum),
                    g_new_enum as *const () as usize,
                    &O_NEW_ENUM,
                ),
                (
                    offset_of!(IShellWindows_Vtbl, Register),
                    g_register as *const () as usize,
                    &O_REGISTER,
                ),
            ],
        );
    }

    mod desktop;

    /// CLSID_ShellWindows.
    const CLSID_SHELL_WINDOWS: GUID = GUID::from_u128(0x9ba05972_f6a8_11cf_a442_00a0c90a8f39);
    /// LIBID_SHDocVw, the type library IShellWindows is described in (version 1.1).
    const LIBID_SHDOCVW: GUID = GUID::from_u128(0xeab22ac0_30c1_11cf_a7eb_0000c05bae0b);
    const CLSCTX_LOCAL_SERVER: u32 = 4;
    const REGCLS_MULTIPLEUSE: u32 = 1;
    const COINIT_MULTITHREADED: u32 = 0;

    static WINDOWS: Mutex<Windows> = Mutex::new(Windows {
        list: Vec::new(),
        next: 0,
    });

    /// The server's holds (used to end an on-demand server; the desktop's own never ends).
    static LIFE: Mutex<Life> = Mutex::new(Life::new());

    fn life() -> std::sync::MutexGuard<'static, Life> {
        LIFE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One hold on the server, given back on drop.
    struct Hold(());

    impl Hold {
        fn new() -> Option<Self> {
            life().acquire().then_some(Self(()))
        }
    }

    impl Drop for Hold {
        fn drop(&mut self) {
            life().release(Instant::now());
        }
    }

    /// SHDocVw type information (IShellWindows', the desktop browser's IWebBrowser2), when the
    /// type library is registered.
    struct TypeInfo(ITypeInfo);
    // SAFETY: oleaut32's ITypeInfo objects are free-threaded (Wine's and Windows' type
    // libraries are shared across apartments and guarded internally); this one is only read.
    unsafe impl Send for TypeInfo {}
    // SAFETY: as above.
    unsafe impl Sync for TypeInfo {}
    static TYPEINFO: OnceLock<Option<TypeInfo>> = OnceLock::new();

    type LoadRegTypeLib =
        unsafe extern "system" fn(*const GUID, u16, u16, u32, *mut *mut c_void) -> HRESULT;

    fn type_info() -> Option<&'static ITypeInfo> {
        shdocvw_info(&TYPEINFO, &IShellWindows::IID, "IShellWindows")
    }

    /// The type information of interface `iid` in SHDocVw 1.1, loaded once into `cell`.
    fn shdocvw_info(
        cell: &'static OnceLock<Option<TypeInfo>>,
        iid: &GUID,
        name: &str,
    ) -> Option<&'static ITypeInfo> {
        cell.get_or_init(|| {
            let f: LoadRegTypeLib = proc("oleaut32.dll", c"LoadRegTypeLib")?;
            let mut lib: *mut c_void = std::ptr::null_mut();
            // SAFETY: f is oleaut32's LoadRegTypeLib (signature above); lib is a valid out pointer.
            let hr = unsafe { f(&LIBID_SHDOCVW, 1, 1, 0, &mut lib) };
            if hr.is_err() || lib.is_null() {
                crate::err!("shellwindows", "no SHDocVw type library: {:#x}", hr.0);
                return None;
            }
            // SAFETY: LoadRegTypeLib succeeded: lib is an owned ITypeLib reference.
            let lib = unsafe { ITypeLib::from_raw(lib) };
            // SAFETY: a plain COM call on a live type library.
            match unsafe { lib.GetTypeInfoOfGuid(iid) } {
                Ok(t) => Some(TypeInfo(t)),
                Err(e) => {
                    crate::err!("shellwindows", "no {name} type info: {:#x}", e.code().0);
                    None
                }
            }
        })
        .as_ref()
        .map(|t| &t.0)
    }

    /// IDispatch::GetIDsOfNames through type information `info` (null arrays are E_INVALIDARG:
    /// Wine's ITypeInfo::GetIDsOfNames writes `ids` unchecked).
    fn dispatch_ids(
        info: Option<&ITypeInfo>,
        names: *const PCWSTR,
        n: u32,
        ids: *mut i32,
    ) -> Result<()> {
        if n > 0 && (names.is_null() || ids.is_null()) {
            return Err(windows::Win32::Foundation::E_INVALIDARG.into());
        }
        let t = info.ok_or(windows::core::Error::from(E_NOTIMPL))?;
        // SAFETY: the caller's arrays (names: n strings, ids: n slots, both non-null when n > 0),
        // passed through as given.
        unsafe { t.GetIDsOfNames(names, n, ids) }
    }

    /// IDispatch::Invoke through type information `info` on interface pointer `this` (the
    /// interface the type information describes, of the object being called).
    #[allow(
        clippy::too_many_arguments,
        reason = "IDispatch::Invoke's own arguments, passed through"
    )]
    fn dispatch_invoke(
        info: Option<&ITypeInfo>,
        this: *mut c_void,
        id: i32,
        flags: DISPATCH_FLAGS,
        params: *const DISPPARAMS,
        result: *mut VARIANT,
        excep: *mut EXCEPINFO,
        argerr: *mut u32,
    ) -> Result<()> {
        let t = info.ok_or(windows::core::Error::from(E_NOTIMPL))?;
        // SAFETY: `this` is the described interface of a live object of ours; the other arguments
        // are the caller's, passed through as IDispatch::Invoke received them.
        unsafe { t.Invoke(this, id, flags, params.cast_mut(), result, excep, argerr) }
    }

    /// A function of a system DLL, loaded on first use.
    fn proc<T: Copy>(dll: &str, name: &std::ffi::CStr) -> Option<T> {
        const { assert!(std::mem::size_of::<T>() == std::mem::size_of::<usize>()) };
        let w: Vec<u16> = dll.encode_utf16().chain([0]).collect();
        // SAFETY: w is NUL-terminated and alive for the call.
        let m = unsafe { LoadLibraryW(PCWSTR(w.as_ptr())) }.ok()?;
        // SAFETY: m is a loaded module; name is NUL-terminated.
        let f = unsafe { GetProcAddress(m, PCSTR(name.as_ptr().cast())) }?;
        // SAFETY: T is the export's function pointer type (the callers name it), pointer-sized.
        Some(unsafe { std::mem::transmute_copy(&f) })
    }

    #[implement(IShellWindows)]
    struct ShellWindows {
        _hold: Hold,
    }

    impl IDispatch_Impl for ShellWindows_Impl {
        fn GetTypeInfoCount(&self) -> Result<u32> {
            Ok(type_info().is_some() as u32)
        }

        fn GetTypeInfo(&self, itinfo: u32, _lcid: u32) -> Result<ITypeInfo> {
            match type_info() {
                Some(t) if itinfo == 0 => Ok(t.clone()),
                _ => Err(windows::Win32::Foundation::DISP_E_BADINDEX.into()),
            }
        }

        fn GetIDsOfNames(
            &self,
            _riid: *const GUID,
            names: *const PCWSTR,
            n: u32,
            _lcid: u32,
            ids: *mut i32,
        ) -> Result<()> {
            dispatch_ids(type_info(), names, n, ids)
        }

        fn Invoke(
            &self,
            id: i32,
            _riid: *const GUID,
            _lcid: u32,
            flags: DISPATCH_FLAGS,
            params: *const DISPPARAMS,
            result: *mut VARIANT,
            excep: *mut EXCEPINFO,
            argerr: *mut u32,
        ) -> Result<()> {
            let me = self.as_interface::<IShellWindows>();
            dispatch_invoke(
                type_info(),
                me.as_raw(),
                id,
                flags,
                params,
                result,
                excep,
                argerr,
            )
        }
    }

    impl IShellWindows_Impl for ShellWindows_Impl {
        fn Count(&self) -> Result<i32> {
            // The registered windows have no dispatch object here (Wine's registrations carry
            // none either), so the enumerable collection is empty: Count agrees with Item (no
            // object at any index) and _NewEnum (empty). A .NET loop over Count would otherwise
            // get a null from Item. The registrations still answer FindWindowSW.
            Ok(0)
        }

        fn Item(&self, _index: &VARIANT) -> Result<IDispatch> {
            // No window has a dispatch object here (Wine's registrations carry none either):
            // S_FALSE with no object, what Windows answers for an index past the end.
            Err(windows::core::Error::from(S_FALSE))
        }

        fn _NewEnum(&self) -> Result<IUnknown> {
            Ok(EmptyEnum::com()?.into())
        }

        fn Register(
            &self,
            _disp: Ref<IDispatch>,
            hwnd: i32,
            class: ShellWindowTypeConstants,
        ) -> Result<i32> {
            if hwnd == 0 {
                return Err(E_POINTER.into());
            }
            WINDOWS
                .lock()
                .ok()
                .and_then(|mut w| w.register(hwnd, class.0))
                .ok_or_else(|| windows::Win32::Foundation::E_OUTOFMEMORY.into())
        }

        fn RegisterPending(
            &self,
            _thread: i32,
            _loc: *const VARIANT,
            _root: *const VARIANT,
            _class: ShellWindowTypeConstants,
        ) -> Result<i32> {
            Err(E_NOTIMPL.into())
        }

        fn Revoke(&self, cookie: i32) -> Result<()> {
            if WINDOWS.lock().is_ok_and(|mut w| w.revoke(cookie)) {
                Ok(())
            } else {
                Err(windows::core::Error::from(S_FALSE))
            }
        }

        fn OnNavigate(&self, cookie: i32, loc: *const VARIANT) -> Result<()> {
            // SAFETY: loc is the caller's VARIANT (null checked), read only.
            let pidl =
                unsafe { variant_bytes(loc) }.ok_or(windows::core::Error::from(E_NOTIMPL))?;
            if WINDOWS.lock().is_ok_and(|mut w| w.navigate(cookie, &pidl)) {
                Ok(())
            } else {
                Err(windows::Win32::Foundation::E_INVALIDARG.into())
            }
        }

        fn OnActivated(&self, _cookie: i32, _active: VARIANT_BOOL) -> Result<()> {
            Ok(())
        }

        fn FindWindowSW(
            &self,
            loc: *const VARIANT,
            _root: *const VARIANT,
            class: ShellWindowTypeConstants,
            hwnd: *mut i32,
            options: ShellWindowFindWindowOptions,
        ) -> Result<IDispatch> {
            if hwnd.is_null() {
                return Err(E_POINTER.into());
            }
            if class == SWC_DESKTOP {
                // SAFETY: GetDesktopWindow takes no arguments.
                let d: HWND = unsafe { GetDesktopWindow() };
                let h = d.0 as isize as i32;
                // The answers without an object: windows-rs writes the out object only on Ok, so
                // S_OK goes through Err (Error keeps S_OK and converts back to 0); the out pointer
                // stays as the caller (the COM stub: null) set it.
                let answer = match super::desktop_find(options.0, desktop::entry_on()) {
                    super::DesktopFind::Window => Err(windows::core::Error::from_hresult(S_OK)),
                    super::DesktopFind::NoBrowser => Err(windows::core::Error::from(S_FALSE)),
                    super::DesktopFind::Browser => desktop::DesktopBrowser::com(),
                };
                // a browser that could not be made (the server stopping) writes no hwnd
                let failed = matches!(&answer, Err(e) if e.code() != S_OK && e.code() != S_FALSE);
                if !failed {
                    // SAFETY: hwnd is the caller's out value, checked non-null above.
                    unsafe { *hwnd = h };
                }
                return answer;
            }
            // SAFETY: loc is the caller's VARIANT (null checked), read only.
            let found = unsafe { variant_bytes(loc) }
                .and_then(|p| WINDOWS.lock().ok().and_then(|w| w.find(class.0, &p)));
            match found {
                Some(h) => {
                    // SAFETY: hwnd is the caller's out value, checked non-null above.
                    unsafe { *hwnd = h };
                    // Registered windows have no dispatch object here (Register's is not kept).
                    // Windows answers S_OK with the hwnd and no object when SWFO_NEEDDISPATCH is
                    // not set; S_OK goes through Err as above.
                    if (options.0 & SWFO_NEEDDISPATCH.0) != 0 {
                        Err(windows::core::Error::from(S_FALSE))
                    } else {
                        Err(windows::core::Error::from_hresult(S_OK))
                    }
                }
                None => Err(windows::core::Error::from(S_FALSE)),
            }
        }

        fn OnCreated(&self, _cookie: i32, _punk: Ref<IUnknown>) -> Result<()> {
            Ok(())
        }

        fn ProcessAttachDetach(&self, _attach: VARIANT_BOOL) -> Result<()> {
            Ok(())
        }
    }

    /// The bytes of a `VT_ARRAY | VT_UI1` VARIANT (a location's ITEMIDLIST), else None.
    ///
    /// # Safety
    /// `v` is null or points to a valid VARIANT.
    unsafe fn variant_bytes(v: *const VARIANT) -> Option<Vec<u8>> {
        if v.is_null() {
            return None;
        }
        // SAFETY: v is a valid VARIANT (the caller's contract); the union is read by its vt.
        unsafe {
            let inner = &(*v).Anonymous.Anonymous;
            if inner.vt != VT_ARRAY | VT_UI1 {
                return None;
            }
            let sa = inner.Anonymous.parray;
            if sa.is_null() || (*sa).cDims != 1 || (*sa).pvData.is_null() {
                return None;
            }
            let n = (*sa).rgsabound[0].cElements as usize;
            // bounded before the copy (a location past MAX_PIDL is refused, not kept)
            if n > super::MAX_PIDL {
                return None;
            }
            Some(std::slice::from_raw_parts((*sa).pvData as *const u8, n).to_vec())
        }
    }

    /// `_NewEnum` of an empty list.
    #[implement(IEnumVARIANT)]
    struct EmptyEnum {
        _hold: Hold,
    }

    impl EmptyEnum {
        /// A new empty enumerator, its vtable's Clone guarded against a null out pointer.
        fn com() -> Result<IEnumVARIANT> {
            let e: IEnumVARIANT = Self {
                _hold: Hold::new().ok_or(windows::core::Error::from(CO_E_SERVER_STOPPING))?,
            }
            .into();
            patch_slots(
                e.as_raw(),
                &[(
                    std::mem::offset_of!(IEnumVARIANT_Vtbl, Clone),
                    g_clone as *const () as usize,
                    &O_CLONE,
                )],
            );
            Ok(e)
        }
    }

    impl IEnumVARIANT_Impl for EmptyEnum_Impl {
        fn Next(&self, _celt: u32, _rgvar: *mut VARIANT, fetched: *mut u32) -> HRESULT {
            if !fetched.is_null() {
                // SAFETY: the caller's optional out value, non-null.
                unsafe { *fetched = 0 };
            }
            S_FALSE
        }

        fn Skip(&self, _celt: u32) -> HRESULT {
            S_FALSE
        }

        fn Reset(&self) -> Result<()> {
            Ok(())
        }

        fn Clone(&self) -> Result<IEnumVARIANT> {
            EmptyEnum::com()
        }
    }

    #[implement(IClassFactory)]
    struct Factory;

    impl IClassFactory_Impl for Factory_Impl {
        fn CreateInstance(
            &self,
            outer: Ref<IUnknown>,
            riid: *const GUID,
            out: *mut *mut c_void,
        ) -> Result<()> {
            if out.is_null() || riid.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: out is the caller's non-null out pointer.
            unsafe { *out = std::ptr::null_mut() };
            if outer.is_some() {
                return Err(windows::Win32::Foundation::CLASS_E_NOAGGREGATION.into());
            }
            let Some(hold) = Hold::new() else {
                // past its idle time: COM starts a new server for this app
                return Err(CO_E_SERVER_STOPPING.into());
            };
            let sw: IShellWindows = ShellWindows { _hold: hold }.into();
            guard_shell_windows(&sw);
            // SAFETY: riid and out are the caller's (non-null, checked); QueryInterface fills out.
            unsafe { sw.query(riid, out) }.ok()
        }

        fn LockServer(&self, lock: BOOL) -> Result<()> {
            if lock.as_bool() {
                if !life().acquire() {
                    return Err(CO_E_SERVER_STOPPING.into());
                }
            } else {
                life().release(Instant::now());
            }
            Ok(())
        }
    }

    type CoInitializeEx = unsafe extern "system" fn(*mut c_void, u32) -> HRESULT;
    type CoRegisterClassObject =
        unsafe extern "system" fn(*const GUID, *mut c_void, u32, u32, *mut u32) -> HRESULT;
    type CoRevokeClassObject = unsafe extern "system" fn(u32) -> HRESULT;
    /// CO_E_SERVER_STOPPING.
    const CO_E_SERVER_STOPPING: HRESULT = HRESULT(0x8000_4028_u32 as i32);

    /// `explorer.exe /shellwindows -Embedding`: COM started this process for an app's
    /// `CLSID_ShellWindows`; serve it on the COM thread for the life of the process (it ends
    /// with the environment, as the desktop does).
    pub fn serve_on_demand() -> i32 {
        crate::trace!("shellwindows", "started on demand");
        match run(true) {
            // the COM thread ends the process when the server goes idle; it returning means
            // COM could not start: nothing to serve
            Ok(h) => {
                let _ = h.join();
            }
            Err(e) => crate::err!("shellwindows", "cannot start the COM thread: {e}"),
        }
        1
    }

    /// Register the ShellWindows class object from a thread of its own (see the module docs).
    pub fn start() {
        if let Err(e) = run(false) {
            crate::err!("shellwindows", "cannot start the COM thread: {e}");
        }
    }

    /// The COM thread; `on_demand`: it exits the process once the server is idle (`Life`).
    fn run(on_demand: bool) -> std::io::Result<std::thread::JoinHandle<()>> {
        std::thread::Builder::new()
            .name("shellwindows".into())
            .stack_size(256 << 10)
            .spawn(move || {
                let (Some(init), Some(reg)) = (
                    proc::<CoInitializeEx>("ole32.dll", c"CoInitializeEx"),
                    proc::<CoRegisterClassObject>("ole32.dll", c"CoRegisterClassObject"),
                ) else {
                    crate::err!("shellwindows", "ole32 not available");
                    return;
                };
                // SAFETY: init is ole32's CoInitializeEx; no reserved pointer, MTA.
                let hr = unsafe { init(std::ptr::null_mut(), COINIT_MULTITHREADED) };
                if hr.is_err() {
                    crate::err!("shellwindows", "CoInitializeEx: {:#x}", hr.0);
                    return;
                }
                // before the class object exists, so no activation can find the view unpinned
                ON_DEMAND.store(on_demand, Ordering::Release);
                let factory: IClassFactory = Factory.into();
                let mut cookie = 0u32;
                // SAFETY: reg is ole32's CoRegisterClassObject; the CLSID and the cookie are valid
                // for the call; COM keeps its own reference to the factory.
                let hr = unsafe {
                    reg(
                        &CLSID_SHELL_WINDOWS,
                        factory.as_raw(),
                        CLSCTX_LOCAL_SERVER,
                        REGCLS_MULTIPLEUSE,
                        &mut cookie,
                    )
                };
                if hr.is_err() {
                    crate::err!("shellwindows", "CoRegisterClassObject: {:#x}", hr.0);
                    return;
                }
                crate::trace!("shellwindows", "registered (cookie {cookie})");
                // The multithreaded apartment lives while a thread is in it: this one stays,
                // parked, for the life of the process (the desktop's) or until the server is
                // idle (on demand).
                if !on_demand {
                    loop {
                        std::thread::park();
                    }
                }
                life().start(Instant::now());
                while !life().is_idle(Instant::now(), IDLE_EXIT) {
                    idle_turn();
                }
                crate::trace!("shellwindows", "idle: exiting");
                // The class object goes first, so no activation races the exit into
                // CO_E_SERVER_STOPPING (Wine's COM does not retry on it); one that came in before
                // the revoke keeps the server until its objects are released. A crashed client's
                // proxy keeps the server too: Wine has no ping-based cleanup of orphaned stubs.
                if let Some(revoke) =
                    proc::<CoRevokeClassObject>("ole32.dll", c"CoRevokeClassObject")
                {
                    // SAFETY: ole32's CoRevokeClassObject with the cookie registered on this thread.
                    let _ = unsafe { revoke(cookie) };
                }
                while !life().stop_if_free() {
                    idle_turn();
                }
                std::process::exit(0);
            })
    }

    /// One wait of the on-demand idle loop: a second, or (pinned: the exit comes from the
    /// environment's shutdown event) until woken, so a pinned server never wakes on its own.
    fn idle_turn() {
        if life().pinned() {
            std::thread::park();
        } else {
            std::thread::park_timeout(std::time::Duration::from_secs(1));
        }
    }

    /// An on-demand server (`explorer.exe /shellwindows`), set before the first activation.
    static ON_DEMAND: AtomicBool = AtomicBool::new(false);

    type NtSetInformationProcess = unsafe extern "system" fn(isize, u32, *mut c_void, u32) -> i32;
    /// Wine's `ProcessWineMakeProcessSystem` (as crates/vmmate-helper uses it).
    const PROCESS_WINE_MAKE_PROCESS_SYSTEM: u32 = 1000;

    /// An on-demand server that hands out the desktop's view stays until the environment's last
    /// app process exits: shell32's objects reached through the view hold
    /// nothing of ours. It makes itself a Wine system process, so it does not keep the
    /// environment up (app-v7 M3), pins its `Life`, and exits on the shutdown event wineserver
    /// sets when the last user process is gone. Once per process; when Wine refuses, the server
    /// keeps its idle exit (logged).
    pub(super) fn pin_for_environment() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        if !ON_DEMAND.load(Ordering::Acquire) {
            return;
        }
        ONCE.call_once(|| {
            let Some(f) = proc::<NtSetInformationProcess>("ntdll.dll", c"NtSetInformationProcess")
            else {
                crate::err!("shellwindows", "no NtSetInformationProcess: idle exit kept");
                return;
            };
            let mut event: isize = 0;
            // SAFETY: f is ntdll's NtSetInformationProcess on the current process (-1); the info
            // buffer is a HANDLE-sized out value, as the class requires.
            let st = unsafe {
                f(
                    -1,
                    PROCESS_WINE_MAKE_PROCESS_SYSTEM,
                    (&mut event as *mut isize).cast(),
                    size_of::<isize>() as u32,
                )
            };
            if st != 0 || event == 0 {
                crate::err!(
                    "shellwindows",
                    "not a system process ({st:#x}): idle exit kept"
                );
                return;
            }
            let wait = std::thread::Builder::new()
                .name("shellwindows-exit".into())
                .stack_size(64 << 10)
                .spawn(move || {
                    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
                    use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
                    // SAFETY: event is the handle Wine returned above, owned by this process.
                    if unsafe { WaitForSingleObject(HANDLE(event as *mut c_void), INFINITE) }
                        == WAIT_OBJECT_0
                    {
                        crate::trace!("shellwindows", "environment shut down: exiting");
                        std::process::exit(0);
                    }
                });
            if let Err(e) = wait {
                crate::err!("shellwindows", "no exit thread ({e}): idle exit kept");
                return;
            }
            life().pin();
            crate::trace!(
                "shellwindows",
                "desktop view handed out: pinned to the environment"
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_demand_life() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        let mut l = Life::new();
        // not started: never idle
        assert!(!l.is_idle(s(100), IDLE_EXIT));
        l.start(t0);
        assert!(!l.is_idle(s(9), Duration::from_secs(10)));
        assert!(l.acquire());
        assert!(l.acquire());
        assert!(!l.is_idle(s(60), Duration::from_secs(10)), "held");
        l.release(s(60));
        assert!(!l.is_idle(s(80), Duration::from_secs(10)), "still one hold");
        l.release(s(80));
        assert!(!l.is_idle(s(89), Duration::from_secs(10)));
        // a new hold within the idle time resets the clock
        assert!(l.acquire());
        l.release(s(95));
        assert!(!l.is_idle(s(100), Duration::from_secs(10)));
        assert!(l.is_idle(s(105), Duration::from_secs(10)));
        // idle is no stop: an activation racing the revoke is still taken ...
        assert!(l.acquire());
        // ... and holds the server past the revoke until it is released
        assert!(!l.stop_if_free());
        assert!(l.acquire(), "not stopping while held");
        l.release(s(106));
        l.release(s(107));
        assert!(l.stop_if_free());
        // sticky: no activation once stopping
        assert!(!l.acquire());
        assert!(l.stop_if_free());
        // a stray release does not underflow
        l.release(s(108));
        assert_eq!(l.refs, 0);
    }

    #[test]
    fn a_pinned_server_never_goes_idle_or_stops() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let mut l = Life::new();
        l.start(t0);
        assert!(l.acquire());
        assert!(!l.pinned());
        l.pin();
        l.release(t0);
        assert!(l.pinned());
        assert!(!l.is_idle(t0 + Duration::from_secs(3600), IDLE_EXIT));
        assert!(!l.stop_if_free(), "pinned: no stop with nothing held");
        assert!(l.acquire(), "still takes activations");
        l.release(t0);
        // a pin after the revoke (an activation that raced it) still keeps the server
        let mut m = Life::new();
        m.start(t0);
        assert!(m.is_idle(t0 + IDLE_EXIT, IDLE_EXIT));
        assert!(m.acquire());
        assert!(!m.stop_if_free());
        m.pin();
        m.release(t0);
        assert!(!m.stop_if_free());
    }

    #[test]
    fn register_navigate_find_revoke() {
        let mut w = Windows::default();
        let a = w.register(0x100, 0).unwrap();
        let b = w.register(0x200, 0).unwrap();
        assert_ne!(a, b);
        assert_eq!(w.len(), 2);
        // two items (cb 4 and 3) and the terminator; trailing bytes after it do not count
        let pidl = [4u8, 0, 1, 2, 3, 0, 9, 0, 0, 0xee];
        assert!(w.navigate(b, &pidl));
        assert!(!w.navigate(99, &pidl));
        assert_eq!(w.find(0, &pidl[..9]), Some(0x200));
        assert_eq!(w.find(1, &pidl), None, "another class");
        assert_eq!(w.find(0, &[4, 0, 1, 2, 0, 0]), None, "another location");
        assert!(w.revoke(b));
        assert!(!w.revoke(b));
        assert_eq!(w.find(0, &pidl), None);
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn register_and_navigate_are_bounded() {
        let mut w = Windows::default();
        for i in 0..MAX_WINDOWS {
            assert!(w.register(i as i32 + 1, 0).is_some());
        }
        assert_eq!(w.register(0x7777, 0), None, "full list");
        assert_eq!(w.len(), MAX_WINDOWS);
        assert!(w.revoke(1));
        let c = w.register(0x7777, 0).expect("room again after a revoke");
        assert!(
            !w.navigate(c, &vec![0u8; MAX_PIDL + 1]),
            "oversized location"
        );
        assert!(w.navigate(c, &vec![0u8; MAX_PIDL]));
    }

    #[test]
    fn desktop_entry_answers() {
        assert!(desktop_entry_switch(Some("1")));
        assert!(desktop_entry_switch(None), "on since the all-on build");
        assert!(!desktop_entry_switch(Some("0")), "the kill switch");
        for v in [None, Some(""), Some("true"), Some("1 ")] {
            assert!(desktop_entry_switch(v), "{v:?}");
        }
        assert_eq!(desktop_find(0, false), DesktopFind::Window);
        assert_eq!(desktop_find(0, true), DesktopFind::Window);
        assert_eq!(desktop_find(NEED_DISPATCH, true), DesktopFind::Browser);
        assert_eq!(desktop_find(NEED_DISPATCH, false), DesktopFind::NoBrowser);
        // SWFO_INCLUDEPENDING (2) and SWFO_COOKIEPASSED (4) do not ask for the object
        assert_eq!(desktop_find(2 | 4, true), DesktopFind::Window);
        assert_eq!(desktop_find(NEED_DISPATCH | 4, true), DesktopFind::Browser);
    }

    #[test]
    fn browser_services() {
        assert!(browser_service(SID_TOP_LEVEL_BROWSER));
        assert!(browser_service(SID_SHELL_BROWSER));
        // IID_IUnknown, SID_SWebBrowserApp (IID_IWebBrowserApp), IID_IOleWindow
        for sid in [
            0x00000000_0000_0000_c000_000000000046u128,
            0x0002df05_0000_0000_c000_000000000046,
            0x00000114_0000_0000_c000_000000000046,
        ] {
            assert!(!browser_service(sid), "{sid:#x}");
        }
    }

    #[test]
    fn pidl_bytes_stop_at_the_terminator() {
        assert_eq!(pidl_bytes(&[3, 0, 7, 0, 0]), &[3, 0, 7]);
        assert_eq!(pidl_bytes(&[0, 0]), &[] as &[u8]);
        // malformed (cb past the end, cb 1): taken as given
        assert_eq!(pidl_bytes(&[9, 0, 1]), &[9, 0, 1]);
        assert_eq!(pidl_bytes(&[1, 0, 1]), &[1, 0, 1]);
    }
}
