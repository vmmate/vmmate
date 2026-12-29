//! Under Wine (scripts/wine-tests.py): the C ABI the glue calls, and a real cross-apartment proxy
//! (Wine's proxy manager over ncalrpc) with the switch off and on.
//!
//! The proxy test runs each side in a child process (`dump`), since the glue reads the switch once
//! per process. On a Wine whose combase has no vmmate glue (stock Wine) both sides get Wine's
//! E_NOTIMPL and the test says the glue was not exercised; with the glue and vmmate_cosec.dll in
//! system32 the switch-on side must answer as Windows does.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

use super::*;
use crate::{
    E_NOINTERFACE, E_NOTIMPL, EOAC_DYNAMIC_CLOAKING, MSHCTX_DIFFERENTMACHINE, RPC_C_AUTHN_DEFAULT,
    RPC_C_AUTHN_LEVEL_CONNECT, RPC_C_AUTHN_LEVEL_PKT_PRIVACY, RPC_C_AUTHN_WINNT,
    RPC_C_AUTHZ_DEFAULT, RPC_C_IMP_LEVEL_DELEGATE, RPC_C_IMP_LEVEL_IDENTIFY,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};

type Ptr = *mut c_void;
const DEFAULT_PRINCIPAL: *const u16 = COLE_DEFAULT as *const u16;
const E_FAIL: Hresult = 0x8000_4005_u32 as i32;

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoTaskMemFree(p: *mut c_void);
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

struct Out {
    hr: Hresult,
    authn: u32,
    authz: u32,
    principal: Option<String>,
    level: u32,
    imp: u32,
    info: usize,
    caps: u32,
}

fn query(m: usize, p: usize) -> Out {
    let mut o = Out {
        hr: 0,
        authn: 0xaa,
        authz: 0xaa,
        principal: None,
        level: 0xaa,
        imp: 0xaa,
        info: 0xaa,
        caps: 0xaa,
    };
    let mut name: *mut u16 = 0xaa as *mut u16;
    let mut info: Ptr = std::ptr::null_mut();
    // SAFETY: every out pointer is a local
    o.hr = unsafe {
        vmmate_cosec_query(
            m as Ptr,
            p as Ptr,
            2,
            0,
            &raw mut o.authn,
            &raw mut o.authz,
            &raw mut name,
            &raw mut o.level,
            &raw mut o.imp,
            &raw mut info,
            &raw mut o.caps,
        )
    };
    o.info = info as usize;
    if o.hr == S_OK && !name.is_null() {
        let mut n = 0;
        // SAFETY: the export returned a NUL-terminated CoTaskMemAlloc string
        unsafe {
            while name.add(n).read() != 0 {
                n += 1;
            }
            o.principal = Some(String::from_utf16_lossy(std::slice::from_raw_parts(
                name, n,
            )));
            CoTaskMemFree(name.cast());
        }
    }
    o
}

fn set(
    m: usize,
    p: usize,
    principal: *const u16,
    level: u32,
    imp: u32,
    info: usize,
    caps: u32,
) -> Hresult {
    // SAFETY: principal is NULL, the default marker or a NUL-terminated local
    unsafe {
        vmmate_cosec_set(
            m as Ptr,
            p as Ptr,
            2,
            0,
            RPC_C_AUTHN_DEFAULT,
            RPC_C_AUTHZ_DEFAULT,
            principal,
            level,
            imp,
            info as Ptr,
            caps,
        )
    }
}

#[test]
fn the_abi_records_and_returns_edges_blanket() {
    let (m, p) = (0x5100_0000, 0x5100_0040);
    // SAFETY: no arguments
    assert_eq!(unsafe { vmmate_cosec_version() }, 1);
    let o = query(m, p);
    assert_eq!(
        (
            o.hr,
            o.authn,
            o.authz,
            o.principal,
            o.level,
            o.imp,
            o.info,
            o.caps
        ),
        (
            S_OK,
            RPC_C_AUTHN_WINNT,
            0,
            None,
            RPC_C_AUTHN_LEVEL_CONNECT,
            RPC_C_IMP_LEVEL_IDENTIFY,
            0,
            0
        )
    );
    let hr = set(
        m,
        p,
        DEFAULT_PRINCIPAL,
        RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
        RPC_C_IMP_LEVEL_IMPERSONATE,
        0,
        EOAC_DYNAMIC_CLOAKING,
    );
    assert_eq!(hr, S_OK);
    let o = query(m, p);
    assert_eq!(
        (o.hr, o.authn, o.level, o.imp, o.caps),
        (
            S_OK,
            RPC_C_AUTHN_WINNT,
            RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            EOAC_DYNAMIC_CLOAKING
        )
    );
    assert_eq!(
        query(m, p + 8).level,
        RPC_C_AUTHN_LEVEL_CONNECT,
        "another interface proxy keeps its own"
    );

    let name = w("host/vmmate");
    assert_eq!(set(m, p, name.as_ptr(), 0, 0, 0x7000, 0), S_OK);
    let o = query(m, p);
    assert_eq!(
        (o.principal.as_deref(), o.info),
        (Some("host/vmmate"), 0x7000)
    );
    assert_eq!(set(m, p, std::ptr::null(), 0, 0, 0, 0), S_OK);
    assert_eq!(
        query(m, p).principal.as_deref(),
        Some("host/vmmate"),
        "NULL keeps the principal"
    );

    // SAFETY: every out pointer is NULL
    let hr = unsafe {
        vmmate_cosec_query(
            m as Ptr,
            p as Ptr,
            2,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(
        hr, S_OK,
        "all NULL outs (Wine's conformance test of Windows)"
    );

    // SAFETY: a manager key only, never dereferenced
    unsafe { vmmate_cosec_forget(m as Ptr) };
    assert_eq!(query(m, p).level, RPC_C_AUTHN_LEVEL_CONNECT);
    assert_eq!(query(m, p).principal, None);
}

#[test]
fn the_abi_refuses_what_windows_refuses() {
    let (m, p) = (0x5200_0000_usize, 0x5200_0040_usize);
    let call = |proxy: usize, kind: u32, ctx: u32, principal: *const u16, authn: u32| {
        // SAFETY: principal is the default marker or a NUL-terminated local
        unsafe {
            vmmate_cosec_set(
                m as Ptr,
                proxy as Ptr,
                kind,
                ctx,
                authn,
                RPC_C_AUTHZ_DEFAULT,
                principal,
                RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                std::ptr::null_mut(),
                0,
            )
        }
    };
    assert_eq!(
        call(0, 2, 0, DEFAULT_PRINCIPAL, RPC_C_AUTHN_DEFAULT),
        E_INVALIDARG
    );
    assert_eq!(
        call(p, 0, 0, DEFAULT_PRINCIPAL, RPC_C_AUTHN_DEFAULT),
        E_NOINTERFACE
    );
    assert_eq!(
        call(
            p,
            2,
            MSHCTX_DIFFERENTMACHINE,
            DEFAULT_PRINCIPAL,
            RPC_C_AUTHN_DEFAULT
        ),
        E_NOTIMPL
    );
    assert_eq!(call(p, 2, 0, DEFAULT_PRINCIPAL, 0xdead_beef), E_INVALIDARG);
    let long = vec![b'a' as u16; MAX_PRINCIPAL + 1]
        .into_iter()
        .chain([0])
        .collect::<Vec<_>>();
    assert_eq!(
        call(p, 2, 0, long.as_ptr(), RPC_C_AUTHN_DEFAULT),
        E_INVALIDARG
    );
    assert_eq!(
        call(p, 2, 0, long[1..].as_ptr(), RPC_C_AUTHN_DEFAULT),
        S_OK,
        "MAX_PRINCIPAL units fit"
    );
    assert_eq!(
        call(p, 1, 3, DEFAULT_PRINCIPAL, RPC_C_AUTHN_DEFAULT),
        S_OK,
        "IUnknown, MSHCTX_INPROC"
    );
    assert_eq!(set(m, p, DEFAULT_PRINCIPAL, 0, 5, 0, 0), E_INVALIDARG);
    assert_eq!(
        query(m, p).imp,
        RPC_C_IMP_LEVEL_IMPERSONATE,
        "a refused set changes nothing"
    );
    // SAFETY: a manager key only, never dereferenced
    unsafe { vmmate_cosec_forget(m as Ptr) };
}

static MADE: AtomicU32 = AtomicU32::new(0);

unsafe extern "C" fn make_ok(ctx: Ptr, out: *mut Ptr) -> Hresult {
    MADE.fetch_add(1, Ordering::SeqCst);
    // SAFETY: out is the export's local
    unsafe { out.write(ctx) };
    S_OK
}

unsafe extern "C" fn make_fail(_ctx: Ptr, _out: *mut Ptr) -> Hresult {
    MADE.fetch_add(1, Ordering::SeqCst);
    E_FAIL
}

#[test]
fn copies_start_from_the_default_blanket() {
    let (m, p, c) = (0x5300_0000_usize, 0x5300_0040_usize, 0x5300_0080_usize);
    assert_eq!(
        set(m, c, DEFAULT_PRINCIPAL, 6, 3, 0, 0),
        S_OK,
        "a stale entry at the copy's address"
    );
    let copy = |kind: u32, out: *mut Ptr, make: Option<MakeCopy>| {
        // SAFETY: out is NULL or a local; the factories follow MakeCopy's contract
        unsafe { vmmate_cosec_copy(m as Ptr, p as Ptr, kind, 0, out, make, c as Ptr) }
    };
    let mut out: Ptr = 1 as Ptr;
    let before = MADE.load(Ordering::SeqCst);
    assert_eq!(
        copy(1, &raw mut out, Some(make_ok)),
        E_INVALIDARG,
        "IUnknown cannot be copied"
    );
    assert!(out.is_null());
    assert_eq!(copy(0, &raw mut out, Some(make_ok)), E_NOINTERFACE);
    assert_eq!(copy(2, std::ptr::null_mut(), Some(make_ok)), E_INVALIDARG);
    assert_eq!(copy(2, &raw mut out, None), E_INVALIDARG);
    assert_eq!(
        MADE.load(Ordering::SeqCst),
        before,
        "nothing built for a refused copy"
    );

    out = 1 as Ptr;
    assert_eq!(copy(2, &raw mut out, Some(make_fail)), E_FAIL);
    assert!(out.is_null());
    assert_eq!(copy(2, &raw mut out, Some(make_ok)), S_OK);
    assert_eq!(out as usize, c);
    assert_eq!(
        query(m, c).level,
        RPC_C_AUTHN_LEVEL_CONNECT,
        "the copy has the default blanket"
    );
    // SAFETY: a manager key only, never dereferenced
    unsafe { vmmate_cosec_forget(m as Ptr) };
}

// ---- a real proxy: Wine's proxy manager over ncalrpc, cross-apartment in this process ----

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Guid(u32, u16, u16, [u8; 8]);

const fn ole(d1: u32) -> Guid {
    Guid(d1, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46])
}
const IID_IUNKNOWN: Guid = ole(0);
const IID_ICLASSFACTORY: Guid = ole(1);
const IID_IMARSHAL: Guid = ole(3);

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: Ptr, flags: u32) -> Hresult;
    fn CoUninitialize();
    fn CreateStreamOnHGlobal(h: Ptr, delete: i32, out: *mut Ptr) -> Hresult;
    fn CoMarshalInterface(
        stream: Ptr,
        iid: *const Guid,
        unk: Ptr,
        ctx: u32,
        pv: Ptr,
        flags: u32,
    ) -> Hresult;
    fn CoUnmarshalInterface(stream: Ptr, iid: *const Guid, out: *mut Ptr) -> Hresult;
    fn CoSetProxyBlanket(
        proxy: Ptr,
        authn: u32,
        authz: u32,
        name: *const u16,
        level: u32,
        imp: u32,
        info: Ptr,
        caps: u32,
    ) -> Hresult;
    fn CoQueryProxyBlanket(
        proxy: Ptr,
        authn: *mut u32,
        authz: *mut u32,
        name: *mut *mut u16,
        level: *mut u32,
        imp: *mut u32,
        info: *mut Ptr,
        caps: *mut u32,
    ) -> Hresult;
    fn CoCopyProxy(proxy: Ptr, copy: *mut Ptr) -> Hresult;
}

/// The vtable slot `i` of COM object `obj`.
///
/// # Safety
/// `obj` is a live COM object with at least i + 1 slots.
unsafe fn slot(obj: Ptr, i: usize) -> *const c_void {
    // SAFETY: obj's first word is its vtable (contract)
    unsafe { obj.cast::<*const *const c_void>().read().add(i).read() }
}

fn qi(obj: Ptr, iid: &Guid) -> Ptr {
    let mut out = std::ptr::null_mut();
    // SAFETY: slot 0 of a live COM object is QueryInterface
    let f: unsafe extern "system" fn(Ptr, *const Guid, *mut Ptr) -> Hresult =
        unsafe { std::mem::transmute(slot(obj, 0)) };
    // SAFETY: as above
    unsafe { f(obj, iid, &raw mut out) };
    out
}

fn release(obj: Ptr) {
    // SAFETY: slot 2 of a live COM object is Release
    let f: unsafe extern "system" fn(Ptr) -> u32 = unsafe { std::mem::transmute(slot(obj, 2)) };
    // SAFETY: as above; the caller owns one reference
    unsafe { f(obj) };
}

/// IClassFactory::CreateInstance through `factory`: the server answers E_NOINTERFACE and counts the
/// call (Wine's proxy of LockServer is a stub, so CreateInstance is the round trip).
fn create(factory: Ptr) -> String {
    let mut out = std::ptr::null_mut();
    // SAFETY: slot 3 of IClassFactory is CreateInstance
    let f: unsafe extern "system" fn(Ptr, Ptr, *const Guid, *mut Ptr) -> Hresult =
        unsafe { std::mem::transmute(slot(factory, 3)) };
    // SAFETY: as above
    let hr = unsafe { f(factory, std::ptr::null_mut(), &IID_IUNKNOWN, &raw mut out) };
    format!("{hr:#x} calls={}", CALLS.swap(0, Ordering::SeqCst))
}

fn rewind(stream: Ptr) {
    // SAFETY: slot 5 of IStream is Seek(move, origin, newpos)
    let f: unsafe extern "system" fn(Ptr, i64, u32, *mut u64) -> Hresult =
        unsafe { std::mem::transmute(slot(stream, 5)) };
    // SAFETY: as above
    unsafe { f(stream, 0, 0, std::ptr::null_mut()) };
}

#[repr(C)]
struct FactoryVtbl {
    qi: unsafe extern "system" fn(Ptr, *const Guid, *mut Ptr) -> Hresult,
    add_ref: unsafe extern "system" fn(Ptr) -> u32,
    release: unsafe extern "system" fn(Ptr) -> u32,
    create_instance: unsafe extern "system" fn(Ptr, Ptr, *const Guid, *mut Ptr) -> Hresult,
    lock_server: unsafe extern "system" fn(Ptr, i32) -> Hresult,
}

#[repr(C)]
struct Factory {
    vtbl: &'static FactoryVtbl,
}

static CALLS: AtomicI32 = AtomicI32::new(0);

unsafe extern "system" fn f_qi(this: Ptr, iid: *const Guid, out: *mut Ptr) -> Hresult {
    // SAFETY: COM passes a valid IID and out pointer
    unsafe {
        if *iid == IID_IUNKNOWN || *iid == IID_ICLASSFACTORY {
            out.write(this);
            S_OK
        } else {
            out.write(std::ptr::null_mut());
            E_NOINTERFACE
        }
    }
}
unsafe extern "system" fn f_add_ref(_: Ptr) -> u32 {
    2
}
unsafe extern "system" fn f_release(_: Ptr) -> u32 {
    1
}
unsafe extern "system" fn f_create(_: Ptr, _: Ptr, _: *const Guid, out: *mut Ptr) -> Hresult {
    CALLS.fetch_add(1, Ordering::SeqCst);
    // SAFETY: COM passes a valid out pointer
    unsafe { out.write(std::ptr::null_mut()) };
    E_NOINTERFACE
}
unsafe extern "system" fn f_lock(_: Ptr, _: i32) -> Hresult {
    S_OK
}

/// A static class factory: never freed, so its reference count does not matter.
static FACTORY: Factory = Factory {
    vtbl: &FactoryVtbl {
        qi: f_qi,
        add_ref: f_add_ref,
        release: f_release,
        create_instance: f_create,
        lock_server: f_lock,
    },
};

fn edge_blanket(obj: Ptr) -> Hresult {
    // SAFETY: obj is a live interface pointer
    unsafe {
        CoSetProxyBlanket(
            obj,
            RPC_C_AUTHN_DEFAULT,
            RPC_C_AUTHZ_DEFAULT,
            DEFAULT_PRINCIPAL,
            RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            std::ptr::null_mut(),
            EOAC_DYNAMIC_CLOAKING,
        )
    }
}

fn blanket(obj: Ptr) -> String {
    let (mut authn, mut authz, mut level, mut imp, mut caps) = (0u32, 0u32, 0u32, 0u32, 0u32);
    let mut name: *mut u16 = std::ptr::null_mut();
    let mut info: Ptr = std::ptr::null_mut();
    // SAFETY: obj is a live interface pointer; every out pointer is a local
    let hr = unsafe {
        CoQueryProxyBlanket(
            obj,
            &raw mut authn,
            &raw mut authz,
            &raw mut name,
            &raw mut level,
            &raw mut imp,
            &raw mut info,
            &raw mut caps,
        )
    };
    if !name.is_null() {
        // SAFETY: CoTaskMemAlloc'd by QueryBlanket
        unsafe { CoTaskMemFree(name.cast()) };
    }
    format!(
        "{hr:#x} {authn} {authz} {level} {imp} {caps:#x} name={}",
        !name.is_null()
    )
}

#[test]
#[ignore = "the child process of a_real_proxy_answers_as_windows_with_the_switch_on"]
fn dump() {
    let say = |k: &str, v: String| println!("COSEC {k} {v}");
    // SAFETY: plain COM calls on this thread and the host thread; every pointer is checked
    unsafe {
        let mut streams = [std::ptr::null_mut(); 2];
        for s in &mut streams {
            assert_eq!(CreateStreamOnHGlobal(std::ptr::null_mut(), 1, s), S_OK);
        }
        let addrs = streams.map(|s| s as usize);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            assert!(CoInitializeEx(std::ptr::null_mut(), 0) >= 0);
            for s in addrs {
                let hr = CoMarshalInterface(
                    s as Ptr,
                    &IID_ICLASSFACTORY,
                    (&raw const FACTORY).cast_mut().cast(),
                    3,
                    std::ptr::null_mut(),
                    0,
                );
                assert_eq!(hr, S_OK);
            }
            ready_tx.send(()).unwrap();
            // Parked on purpose until the process exits: Wine's rpcrt4 RpcServerUnregisterIf(wait)
            // can lose the CallsCompletedEvent wakeup when a call completes during the unregister
            // (lost-wakeup race, backlog FLK-RPC1), and the MTA's
            // teardown unregisters IRemUnknown that way right after the STA's last RemRelease.
            // CoUninitialize here, or this thread exiting (combase releases the apartment on thread
            // detach), would hang the child. This works around the engine bug, it does not fix it.
            loop {
                std::thread::park();
            }
        });
        ready_rx.recv().unwrap();
        assert!(CoInitializeEx(std::ptr::null_mut(), 2) >= 0);
        rewind(streams[0]);
        let mut proxy = std::ptr::null_mut();
        assert_eq!(
            CoUnmarshalInterface(streams[0], &IID_ICLASSFACTORY, &raw mut proxy),
            S_OK
        );
        say(
            "isproxy",
            format!("{}", proxy != (&raw const FACTORY).cast_mut().cast()),
        );

        let marshal = qi(proxy, &IID_IMARSHAL);
        say(
            "local",
            format!(
                "{:#x}",
                if marshal.is_null() {
                    -1
                } else {
                    edge_blanket(marshal)
                }
            ),
        );
        say("set", format!("{:#x}", edge_blanket(proxy)));
        say("query", blanket(proxy));
        let nulls = CoQueryProxyBlanket(
            proxy,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        say("nulls", format!("{nulls:#x}"));
        let unk = qi(proxy, &IID_IUNKNOWN);
        say("unk", blanket(unk));
        let invalid = CoSetProxyBlanket(
            proxy,
            0xdead_beef,
            RPC_C_AUTHZ_DEFAULT,
            DEFAULT_PRINCIPAL,
            6,
            3,
            std::ptr::null_mut(),
            0,
        );
        say("invalid", format!("{invalid:#x}"));
        say("call", create(proxy));

        let mut copy = std::ptr::null_mut();
        let hr = CoCopyProxy(proxy, &raw mut copy);
        if hr == S_OK {
            let back = qi(copy, &IID_ICLASSFACTORY);
            say(
                "copy",
                format!(
                    "{hr:#x} distinct={} qi_original={}",
                    copy != proxy,
                    back == proxy
                ),
            );
            release(back);
            say("copyquery", blanket(copy));
            say("copycall", create(copy));
            let hr = CoSetProxyBlanket(
                copy,
                RPC_C_AUTHN_DEFAULT,
                RPC_C_AUTHZ_DEFAULT,
                DEFAULT_PRINCIPAL,
                6,
                RPC_C_IMP_LEVEL_DELEGATE,
                std::ptr::null_mut(),
                0,
            );
            say(
                "copyset",
                format!("{hr:#x} copy={} original={}", blanket(copy), blanket(proxy)),
            );
            release(copy);
        } else {
            say("copy", format!("{hr:#x}"));
        }
        let mut ucopy = std::ptr::null_mut();
        say(
            "copyunk",
            format!("{:#x}", CoCopyProxy(unk, &raw mut ucopy)),
        );

        if !marshal.is_null() {
            release(marshal);
        }
        release(unk);
        release(proxy);
        rewind(streams[1]);
        let mut again = std::ptr::null_mut();
        assert_eq!(
            CoUnmarshalInterface(streams[1], &IID_ICLASSFACTORY, &raw mut again),
            S_OK
        );
        say("again", blanket(again));
        release(again);
        for s in streams {
            release(s);
        }
        CoUninitialize();
    }
}

fn run(on: bool) -> BTreeMap<String, String> {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "win::tests::dump",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]);
    if on {
        cmd.env("VMMATE_COSEC", "1");
    } else {
        cmd.env_remove("VMMATE_COSEC");
    }
    let out = cmd.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child (switch {on}) failed:\n{text}\n{err}"
    );
    text.lines()
        .filter_map(|l| l.split_once("COSEC ").map(|(_, rest)| rest))
        .filter_map(|l| l.split_once(' '))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

const NOTIMPL: &str = "0x80004001";

#[test]
fn a_real_proxy_answers_as_windows_with_the_switch_on() {
    let off = run(false);
    assert_eq!(off["isproxy"], "true");
    assert_eq!(off["set"], NOTIMPL, "{off:?}");
    assert!(off["query"].starts_with(NOTIMPL), "{off:?}");
    assert!(off["copy"].starts_with(NOTIMPL), "{off:?}");
    assert_eq!(
        off["call"], "0x80004002 calls=1",
        "calls work without a blanket"
    );

    let on = run(true);
    if on["set"] == NOTIMPL {
        assert_eq!(on, off, "the switch changed something without the glue");
        println!(
            "combase without the vmmate glue or module: both sides compared, the glue not exercised"
        );
        return;
    }
    println!("vmmate glue active: {on:?}");
    let ok = |k: &str, v: &str| assert_eq!(on[k], v, "{k}: {on:?}");
    ok("local", "0x80004002");
    ok("set", "0x0");
    ok("query", "0x0 10 0 6 3 0x40 name=false");
    ok("nulls", "0x0");
    ok("unk", "0x0 10 0 2 2 0x0 name=false");
    ok("invalid", "0x80070057");
    ok("call", "0x80004002 calls=1");
    ok("copy", "0x0 distinct=true qi_original=true");
    ok("copyquery", "0x0 10 0 2 2 0x0 name=false");
    ok("copycall", "0x80004002 calls=1");
    ok(
        "copyset",
        "0x0 copy=0x0 10 0 6 4 0x0 name=false original=0x0 10 0 6 3 0x40 name=false",
    );
    ok("copyunk", "0x80070057");
    ok("again", "0x0 10 0 2 2 0x0 name=false");
}
