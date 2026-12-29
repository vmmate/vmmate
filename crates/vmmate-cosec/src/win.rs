//! The Windows side: the exports combase's glue calls, and their tests under Wine.

use std::ffi::c_void;

use std::sync::atomic::{AtomicU8, Ordering};

use crate::comreg::{self, Host};
use crate::{
    ABI_VERSION, COLE_DEFAULT, E_INVALIDARG, E_OUTOFMEMORY, Hresult, Kind, MAX_PRINCIPAL,
    Principal, REGISTRY, S_OK, SetArgs, check_copy, check_target,
};

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoTaskMemAlloc(size: usize) -> *mut c_void;
    fn CoWaitForMultipleHandles(
        flags: u32,
        timeout: u32,
        count: u32,
        handles: *const *mut c_void,
        index: *mut u32,
    ) -> Hresult;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(sa: *mut c_void, manual: i32, initial: i32, name: *const u16) -> *mut c_void;
    fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> *mut c_void;
    fn SetEvent(event: *mut c_void) -> i32;
    fn ResetEvent(event: *mut c_void) -> i32;
    fn CloseHandle(h: *mut c_void) -> i32;
    fn GetTickCount() -> u32;
}

const EVENT_MODIFY_STATE: u32 = 0x0002;

/// Builds a private copy of an interface proxy (combase glue, with Wine's proxy machinery) and
/// stores it, with one reference, in `out`.
pub type MakeCopy = unsafe extern "C" fn(ctx: *mut c_void, out: *mut *mut c_void) -> Hresult;

vmmate_modrt::exports! {
    module COSEC = "vmmate_cosec", abi "C";
    fn vmmate_cosec_version() -> u32 => version;
    fn vmmate_cosec_query(manager: *const c_void, proxy: *const c_void, kind: u32, dest_ctx: u32,
        authn_svc: *mut u32, authz_svc: *mut u32, principal: *mut *mut u16, authn_level: *mut u32,
        imp_level: *mut u32, auth_info: *mut *mut c_void, capabilities: *mut u32) -> Hresult => query;
    fn vmmate_cosec_set(manager: *const c_void, proxy: *const c_void, kind: u32, dest_ctx: u32,
        authn_svc: u32, authz_svc: u32, principal: *const u16, authn_level: u32, imp_level: u32,
        auth_info: *mut c_void, capabilities: u32) -> Hresult => set;
    fn vmmate_cosec_copy(manager: *const c_void, proxy: *const c_void, kind: u32, dest_ctx: u32,
        out: *mut *mut c_void, make: Option<MakeCopy>, ctx: *mut c_void) -> Hresult => copy;
    fn vmmate_cosec_forget(manager: *const c_void) -> () => forget;
    fn vmmate_comreg_activate(ctx: *mut c_void, clsid: *const [u8; 16], ask: Option<Ask>,
        start: Option<Start>, out: *mut Hresult) -> i32 => comreg_activate;
    fn vmmate_comreg_registered(clsid: *const [u8; 16]) -> () => comreg_registered;
}

/// combase glue (patch 0276): asks RpcSs for the class object of the activation `ctx`, keeping it
/// there; a success when RpcSs had it.
pub type Ask = unsafe extern "C" fn(ctx: *mut c_void) -> Hresult;
/// combase glue: starts the server of the activation `ctx` (a service, a LocalServer32, a
/// surrogate); 0 when one started, with its process handle in `server` (NULL: none to watch),
/// else the last start's failure.
pub type Start = unsafe extern "C" fn(ctx: *mut c_void, server: *mut *mut c_void) -> Hresult;

fn version() -> Option<u32> {
    Some(ABI_VERSION)
}

/// IClientSecurity::QueryBlanket on interface proxy `proxy` of proxy manager `manager`. `kind` is
/// what the glue found `proxy` to be (0 not an interface proxy, 1 the object's IUnknown, 2 an
/// interface proxy); `dest_ctx` is the manager's MSHCTX. Every out pointer may be NULL. The
/// principal is allocated with CoTaskMemAlloc (NULL when there is none).
///
/// # Safety
/// Each non-NULL out pointer is writable.
#[allow(
    clippy::too_many_arguments,
    reason = "IClientSecurity::QueryBlanket's parameters"
)]
unsafe fn query(
    manager: *const c_void,
    proxy: *const c_void,
    kind: u32,
    dest_ctx: u32,
    authn_svc: *mut u32,
    authz_svc: *mut u32,
    principal: *mut *mut u16,
    authn_level: *mut u32,
    imp_level: *mut u32,
    auth_info: *mut *mut c_void,
    capabilities: *mut u32,
) -> Option<Hresult> {
    if let Err(hr) = check_target(proxy.is_null(), Kind::from_abi(kind), dest_ctx) {
        return Some(hr);
    }
    let b = REGISTRY.get(manager as usize, proxy as usize);
    if !principal.is_null() {
        let name = match &b.principal {
            None => std::ptr::null_mut(),
            Some(n) => {
                // SAFETY: CoTaskMemAlloc has no preconditions
                let p = unsafe { CoTaskMemAlloc((n.len() + 1) * 2) }.cast::<u16>();
                if p.is_null() {
                    return Some(E_OUTOFMEMORY);
                }
                // SAFETY: p has room for n.len() + 1 units
                unsafe {
                    std::ptr::copy_nonoverlapping(n.as_ptr(), p, n.len());
                    p.add(n.len()).write(0);
                }
                p
            }
        };
        // SAFETY: non-NULL out pointer, writable (contract)
        unsafe { principal.write(name) };
    }
    // SAFETY: each non-NULL out pointer is writable (contract)
    unsafe {
        for (out, v) in [
            (authn_svc, b.authn_svc),
            (authz_svc, b.authz_svc),
            (authn_level, b.authn_level),
            (imp_level, b.imp_level),
            (capabilities, b.capabilities),
        ] {
            if !out.is_null() {
                out.write(v);
            }
        }
        if !auth_info.is_null() {
            auth_info.write(b.auth_info as *mut c_void);
        }
    }
    Some(S_OK)
}

/// The principal argument: COLE_DEFAULT_PRINCIPAL, NULL (keep) or a NUL-terminated name of at most
/// MAX_PRINCIPAL units; None for a longer one.
///
/// # Safety
/// `p` is NULL, COLE_DEFAULT_PRINCIPAL or a NUL-terminated string.
unsafe fn read_principal<'a>(p: *const u16) -> Option<Principal<'a>> {
    if p.is_null() {
        return Some(Principal::Keep);
    }
    if p as usize == COLE_DEFAULT {
        return Some(Principal::Default);
    }
    let mut len = 0;
    // SAFETY: the string is NUL-terminated (contract) and read no further than its terminator
    while unsafe { p.add(len).read() } != 0 {
        len += 1;
        if len > MAX_PRINCIPAL {
            return None;
        }
    }
    // SAFETY: len units before the terminator, valid for the duration of the call
    Some(Principal::Name(unsafe {
        std::slice::from_raw_parts(p, len)
    }))
}

/// IClientSecurity::SetBlanket (arguments as `vmmate_cosec_query`). Records the blanket for the
/// interface proxy after validating it as Windows does; S_OK for a proxy whose transport is
/// ncalrpc (every proxy Wine's combase makes on this machine).
///
/// # Safety
/// `principal` is NULL, COLE_DEFAULT_PRINCIPAL or a NUL-terminated string.
#[allow(
    clippy::too_many_arguments,
    reason = "IClientSecurity::SetBlanket's parameters"
)]
unsafe fn set(
    manager: *const c_void,
    proxy: *const c_void,
    kind: u32,
    dest_ctx: u32,
    authn_svc: u32,
    authz_svc: u32,
    principal: *const u16,
    authn_level: u32,
    imp_level: u32,
    auth_info: *mut c_void,
    capabilities: u32,
) -> Option<Hresult> {
    if let Err(hr) = check_target(proxy.is_null(), Kind::from_abi(kind), dest_ctx) {
        return Some(hr);
    }
    // SAFETY: principal is NULL, the default marker or a NUL-terminated string (contract)
    let Some(principal) = (unsafe { read_principal(principal) }) else {
        return Some(E_INVALIDARG);
    };
    let a = SetArgs {
        authn_svc,
        authz_svc,
        principal,
        authn_level,
        imp_level,
        auth_info: auth_info as usize,
        capabilities,
    };
    Some(match REGISTRY.set(manager as usize, proxy as usize, &a) {
        Ok(()) => S_OK,
        Err(hr) => hr,
    })
}

/// IClientSecurity::CopyProxy: checks the proxy as Windows does, has the glue build the copy with
/// `make(ctx, out)`, and gives the copy the default blanket. `*out` is NULL on failure.
///
/// # Safety
/// `out` is NULL or writable; `make` follows MakeCopy's contract for `ctx`.
unsafe fn copy(
    manager: *const c_void,
    proxy: *const c_void,
    kind: u32,
    dest_ctx: u32,
    out: *mut *mut c_void,
    make: Option<MakeCopy>,
    ctx: *mut c_void,
) -> Option<Hresult> {
    let checked = check_copy(
        proxy.is_null(),
        out.is_null(),
        Kind::from_abi(kind),
        dest_ctx,
    );
    if out.is_null() {
        return Some(checked.err().unwrap_or(E_INVALIDARG));
    }
    // SAFETY: out is writable (contract)
    unsafe { out.write(std::ptr::null_mut()) };
    if let Err(hr) = checked {
        return Some(hr);
    }
    let Some(make) = make else {
        return Some(E_INVALIDARG);
    };
    let mut copy = std::ptr::null_mut();
    // SAFETY: make's contract (the glue's factory and its context)
    let hr = unsafe { make(ctx, &raw mut copy) };
    if hr < 0 || copy.is_null() {
        return Some(if hr < 0 { hr } else { E_OUTOFMEMORY });
    }
    REGISTRY.reset(manager as usize, copy as usize);
    // SAFETY: out is writable (contract)
    unsafe { out.write(copy) };
    Some(S_OK)
}

/// The proxy manager is being destroyed: drop its interface proxies' blankets.
fn forget(manager: *const c_void) -> Option<()> {
    REGISTRY.forget(manager as usize);
    Some(())
}

/// `VMMATE_COM_REGEVENT`, read once: on unless `0` (0 unread, 1 on, 2 off).
static REGEVENT: AtomicU8 = AtomicU8::new(0);

fn regevent_on() -> bool {
    match REGEVENT.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = std::env::var_os("VMMATE_COM_REGEVENT").is_none_or(|v| v != "0");
            REGEVENT.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// An activation through combase's callbacks and this process's events and waits.
struct Activation {
    ctx: *mut c_void,
    ask: Ask,
    start: Start,
    name: [u16; comreg::NAME_UNITS],
}

impl Host for Activation {
    type H = *mut c_void;

    fn ask(&mut self) -> bool {
        // SAFETY: the glue's callback for its own context (vmmate_comreg_activate's contract)
        unsafe { (self.ask)(self.ctx) >= 0 }
    }

    fn start(&mut self) -> Result<Option<Self::H>, Hresult> {
        let mut server = std::ptr::null_mut();
        // SAFETY: as ask
        match unsafe { (self.start)(self.ctx, &raw mut server) } {
            0 => Ok((!server.is_null()).then_some(server)),
            hr => Err(hr),
        }
    }

    fn create_event(&mut self) -> Option<Self::H> {
        // SAFETY: a NUL-terminated name; no security attributes
        let e = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, self.name.as_ptr()) };
        (!e.is_null()).then_some(e)
    }

    fn reset(&mut self, event: Self::H) {
        // SAFETY: an event this activation created
        unsafe { ResetEvent(event) };
    }

    fn wait(&mut self, ms: u32, handles: &[Self::H]) -> Option<usize> {
        let mut index = 0u32;
        // SAFETY: handles.len() valid handles (none: the call fails at once, as 0208's did)
        let hr = unsafe {
            CoWaitForMultipleHandles(
                0,
                ms,
                handles.len() as u32,
                handles.as_ptr(),
                &raw mut index,
            )
        };
        (hr >= 0 && !handles.is_empty()).then_some(index as usize)
    }

    fn close(&mut self, h: Self::H) {
        // SAFETY: a handle this activation owns (the server process from start, or its event)
        unsafe { CloseHandle(h) };
    }

    fn now(&mut self) -> u32 {
        // SAFETY: no preconditions
        unsafe { GetTickCount() }
    }
}

/// The activation's wait for its server's registration (crate::comreg). Returns 0 with the switch
/// off (`VMMATE_COM_REGEVENT=0`) or a missing argument: the glue then runs patch 0208's poll. Else 1,
/// with the activation's result in `out` (S_OK: `ask` kept the object in `ctx`).
///
/// # Safety
/// `clsid` is NULL or points to a GUID; `out` is NULL or writable; `ask` and `start` may be
/// called with `ctx` on this thread until this returns.
unsafe fn comreg_activate(
    ctx: *mut c_void,
    clsid: *const [u8; 16],
    ask: Option<Ask>,
    start: Option<Start>,
    out: *mut Hresult,
) -> Option<i32> {
    let (Some(ask), Some(start)) = (ask, start) else {
        return Some(0);
    };
    if clsid.is_null() || out.is_null() || !regevent_on() {
        return Some(0);
    }
    // SAFETY: a GUID (contract)
    let name = comreg::event_name(unsafe { &*clsid });
    let hr = comreg::activate(&mut Activation {
        ctx,
        ask,
        start,
        name,
    });
    // SAFETY: writable (contract)
    unsafe { out.write(hr) };
    Some(1)
}

/// A server registered class `clsid` with RpcSs: wakes its activators (sets the class's event if one
/// waits), whatever this process's switch says, so an activator never waits on a server whose
/// switch is off.
///
/// # Safety
/// `clsid` is NULL or points to a GUID.
unsafe fn comreg_registered(clsid: *const [u8; 16]) -> Option<()> {
    if clsid.is_null() {
        return Some(());
    }
    // SAFETY: a GUID (contract)
    let name = comreg::event_name(unsafe { &*clsid });
    // SAFETY: a NUL-terminated name
    let e = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
    if !e.is_null() {
        // SAFETY: the event just opened
        unsafe {
            SetEvent(e);
            CloseHandle(e);
        }
    }
    Some(())
}

#[cfg(test)]
mod tests;
