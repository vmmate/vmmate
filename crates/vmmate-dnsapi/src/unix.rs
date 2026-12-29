// SPDX-License-Identifier: LGPL-2.1-or-later
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/dnsapi/libresolv.c
//   Copyright 2021 Hans Leidekker for CodeWeavers
// - dlls/dnsapi/dnsapi.h
//   Copyright 2006 Hans Leidekker
//! The library's face to Wine: `__wine_unix_call_funcs` and `__wine_unix_call_wow64_funcs`, the
//! tables ntdll.so hands dnsapi.dll (64-bit and 32-bit callers), in Wine 11.18's layout
//! (dlls/dnsapi/dnsapi.h, libresolv.c). The return value of every call is a DNS_STATUS, as Wine's.
//!
//! All four calls are ours by default (SEH1, Wine's libresolv path double-frees under
//! concurrent lookups). VMMATE_DNSAPI=0 is the kill switch: every call then goes to Wine's own
//! unix side, beside this library as dnsapi_wine.so (VMMATE_DNSAPI_WINE_SO overrides its path).
//!
//! App memory (the name, the buffers, pExtra's array) is read and written only while this library
//! holds no lock, so a fault there cannot leave one held.
//!
//! pExtra: dnsapi.dll's DnsQuery_UTF8 calls set_serverlist(servers) and then query on the same
//! thread (query.c:222-224). The list goes into a thread-local slot that the thread's next query
//! takes, so it applies to that one query only, never process-wide (Wine's `_res` kept it for
//! every later query of every thread). This layout is upstream's: the C lock patch moves
//! pExtra into query_params and drops the set_serverlist call, so this library needs a dnsapi.dll
//! without that patch (docs/designs/dnsapi-rust.md §5).

use crate::client::{self, Fail, Opts};
use crate::conf::{self, Conf, MAX_SERVERS};
use crate::stats::{Counter, bump};
use std::cell::Cell;
use std::ffi::{CStr, c_void};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, OnceLock};

pub type Entry = unsafe extern "C" fn(*mut c_void) -> u32;
/// The calls of Wine's enum unix_funcs (dlls/dnsapi/dnsapi.h) in order: 11.18's four, then 11.20's
/// unix_get_hostinfo (upstream 67836809), which is always forwarded to Wine's own library. ntdll.so
/// indexes these tables unchecked, so glue/check-unix-funcs.py fails the pregate and the engine build
/// when the engine's enum is not a prefix of this list.
pub const FUNC_NAMES: [&str; 5] = [
    "unix_get_searchlist",
    "unix_get_serverlist",
    "unix_set_serverlist",
    "unix_query",
    "unix_get_hostinfo",
];
pub const COUNT: usize = FUNC_NAMES.len();
pub const GET_SEARCHLIST: usize = 0;
pub const GET_SERVERLIST: usize = 1;
pub const SET_SERVERLIST: usize = 2;
pub const QUERY: usize = 3;
pub const GET_HOSTINFO: usize = 4;

pub const ERROR_SUCCESS: u32 = 0;
pub const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
pub const ERROR_MORE_DATA: u32 = 234;
pub const DNS_ERROR_RCODE_SERVER_FAILURE: u32 = 9002;
pub const DNS_ERROR_RCODE_NAME_ERROR: u32 = 9003;
pub const DNS_ERROR_RCODE_REFUSED: u32 = 9005;
pub const DNS_ERROR_NO_DNS_SERVERS: u32 = 9852;
pub const DNS_ERROR_RCODE_NOT_IMPLEMENTED: u32 = 9004;

pub const DNS_QUERY_ACCEPT_TRUNCATED_RESPONSE: u32 = 0x1;
pub const DNS_QUERY_USE_TCP_ONLY: u32 = 0x2;
pub const DNS_QUERY_NO_RECURSION: u32 = 0x4;

pub const WS_AF_INET: u16 = 2;
pub const WS_AF_INET6: u16 = 23;
/// FIELD_OFFSET(DNS_ADDR_ARRAY, AddrArray) and sizeof(DNS_ADDR) (windns.h, pack(1))
pub const ADDR_ARRAY_HEADER: usize = 32;
pub const DNS_ADDR_SIZE: usize = 64;
/// The longest name we copy in from the app (a valid one is at most 255 bytes plus escapes)
pub const MAX_NAME_IN: usize = 1024;

#[repr(C)]
pub struct SearchlistParams {
    pub list: *mut u16,
    pub len: *mut u32,
}

#[repr(C)]
pub struct ServerlistParams {
    pub family: u16,
    pub addrs: *mut u8,
    pub len: *mut u32,
}

#[repr(C)]
pub struct QueryParams {
    pub name: *const u8,
    pub qtype: u16,
    pub options: u32,
    pub buf: *mut u8,
    pub len: *mut u32,
}

#[repr(C)]
pub struct SearchlistParams32 {
    pub list: u32,
    pub len: u32,
}

#[repr(C)]
pub struct ServerlistParams32 {
    pub family: u16,
    pub addrs: u32,
    pub len: u32,
}

#[repr(C)]
pub struct QueryParams32 {
    pub name: u32,
    pub qtype: u16,
    pub options: u32,
    pub buf: u32,
    pub len: u32,
}

fn p32<T>(p: u32) -> *mut T {
    p as usize as *mut T
}

pub fn enabled() -> bool {
    static E: OnceLock<bool> = OnceLock::new();
    *E.get_or_init(|| switch_on(std::env::var("VMMATE_DNSAPI").ok().as_deref()))
}

/// The switch's reading: on unless the value is exactly "0".
fn switch_on(v: Option<&str>) -> bool {
    v != Some("0")
}

/// The directory this library was loaded from (lib/wine/<arch>-unix)
fn own_dir() -> Option<String> {
    // SAFETY: zeroed is a valid Dl_info, which dladdr fills
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: an address inside this library
    if unsafe { libc::dladdr(own_dir as *const c_void, &mut info) } == 0 || info.dli_fname.is_null()
    {
        return None;
    }
    // SAFETY: dladdr's file name is a NUL-terminated string owned by the loader
    let p = unsafe { CStr::from_ptr(info.dli_fname) }
        .to_string_lossy()
        .into_owned();
    Some(p.rsplit_once('/').map_or(".".into(), |(d, _)| d.to_owned()))
}

fn dl_open(path: &str, mode: i32) -> *mut c_void {
    let Ok(c) = std::ffi::CString::new(path) else {
        return std::ptr::null_mut();
    };
    // SAFETY: a NUL-terminated path
    unsafe { libc::dlopen(c.as_ptr(), mode) }
}

/// Wine's tables, as the addresses dlsym gave: they have as many entries as the engine's enum
/// (possibly fewer than COUNT), and dnsapi.dll of the same engine only calls indexes below that
struct Wine {
    f64: usize,
    f32: Option<usize>,
}

/// The path of Wine's own library: beside this one. VMMATE_DNSAPI_WINE_SO overrides it only in a
/// build with the `test-overrides` feature: a guest sets its children's environment, so a release
/// build never lets it choose a library to load.
fn wine_so_path(dir: &str) -> String {
    #[cfg(feature = "test-overrides")]
    if let Ok(p) = std::env::var("VMMATE_DNSAPI_WINE_SO") {
        return p;
    }
    format!("{dir}/dnsapi_wine.so")
}

fn wine() -> Option<&'static Wine> {
    static W: OnceLock<Option<Wine>> = OnceLock::new();
    W.get_or_init(|| {
        let path = wine_so_path(&own_dir()?);
        let h = dl_open(&path, libc::RTLD_NOW | libc::RTLD_LOCAL);
        if h.is_null() {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "vmmate-dnsapi: cannot load Wine's dnsapi unix side {path}"
            );
            return None;
        }
        // SAFETY: a handle from dlopen and NUL-terminated names
        let (a, b) = unsafe {
            (
                libc::dlsym(h, c"__wine_unix_call_funcs".as_ptr()),
                libc::dlsym(h, c"__wine_unix_call_wow64_funcs".as_ptr()),
            )
        };
        if a.is_null() {
            return None;
        }
        Some(Wine {
            f64: a as usize,
            f32: (!b.is_null()).then_some(b as usize),
        })
    })
    .as_ref()
}

/// Calls Wine's entry `n` (64-bit or WoW64 table)
unsafe fn fwd(n: usize, wow: bool, args: *mut c_void) -> u32 {
    bump(Counter::Forwards);
    let Some(w) = wine() else {
        return DNS_ERROR_RCODE_NOT_IMPLEMENTED;
    };
    let t = if wow {
        match w.f32 {
            Some(t) => t,
            None => return DNS_ERROR_RCODE_NOT_IMPLEMENTED,
        }
    } else {
        w.f64
    };
    // SAFETY: entry n of Wine's table, which has unix_funcs_count entries (C_ASSERT in
    // libresolv.c) and n is below that: the caller is the same engine's dnsapi.dll; the library is
    // never unloaded
    unsafe { (*(t as *const Entry).add(n))(args) }
}

/// The vmmate network namespace's DNS view (engine patch 0140; `vmm_netns_dns_v4`, exported
/// by the engine's ntdll.so): None when the namespace is off or the engine has no such export
/// (upstream Wine), Some(None) for no server, Some(Some(gateway)).
pub type Netns = Option<Option<[u8; 4]>>;

fn netns() -> Netns {
    type F = unsafe extern "C" fn(*mut u8) -> i32;
    static F: OnceLock<Option<F>> = OnceLock::new();
    let f = F.get_or_init(|| {
        let mut h = own_dir().map_or(std::ptr::null_mut(), |d| {
            dl_open(&format!("{d}/ntdll.so"), libc::RTLD_NOW | libc::RTLD_NOLOAD)
        });
        if h.is_null() {
            h = libc::RTLD_DEFAULT;
        }
        // SAFETY: a handle from dlopen (or RTLD_DEFAULT) and a NUL-terminated name
        let p = unsafe { libc::dlsym(h, c"vmm_netns_dns_v4".as_ptr()) };
        // SAFETY: patch 0140's signature: int32_t vmm_netns_dns_v4(uint8_t *out)
        (!p.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, F>(p) })
    });
    let f = (*f)?;
    let mut gw = [0u8; 4];
    // SAFETY: a four-byte buffer, as 0140's callers pass
    match unsafe { f(gw.as_mut_ptr()) } {
        r if r < 0 => None,
        0 => Some(None),
        _ => Some(Some(gw)),
    }
}

/// What a call reads besides its parameters: the configuration, the namespace view, and the
/// server port (53; the tests' fake servers listen elsewhere)
pub struct Env {
    pub conf: Arc<Conf>,
    pub netns: Netns,
    pub port: u16,
}

impl Env {
    pub fn live() -> Self {
        let netns = netns();
        Env {
            conf: if netns.is_some() {
                Arc::new(conf::parse(b"", None))
            } else {
                conf::current()
            },
            netns,
            port: 53,
        }
    }
}

thread_local! {
    /// pExtra's servers for this thread's next query (IPv4, network order); count 0 = none
    static PEXTRA: Cell<(usize, [u32; MAX_SERVERS])> = const { Cell::new((0, [0; MAX_SERVERS])) };
}

/// set_serverlist: `addrs` is an IP4_ARRAY (no pointers inside, so both tables share it)
///
/// # Safety
/// `addrs` is null or points to an IP4_ARRAY of AddrCount entries.
pub unsafe fn serve_set_serverlist(addrs: *const u32) -> u32 {
    let mut v = (0, [0u32; MAX_SERVERS]);
    if !addrs.is_null() {
        // SAFETY: the caller's IP4_ARRAY: AddrCount, then the addresses
        let n = unsafe { addrs.read_unaligned() } as usize;
        v.0 = n.min(MAX_SERVERS);
        for i in 0..v.0 {
            // SAFETY: entry i < AddrCount of the caller's array
            v.1[i] = unsafe { addrs.add(1 + i).read_unaligned() };
        }
    }
    PEXTRA.with(|c| c.set(v));
    ERROR_SUCCESS
}

/// The search list as dnsapi.dll reads it: NUL-terminated UTF-16 strings, then one more NUL
///
/// # Safety
/// `len` is valid; `list` is null or holds `*len` bytes.
pub unsafe fn serve_searchlist(env: &Env, list: *mut u16, len: *mut u32) -> u32 {
    bump(Counter::ListReads);
    let mut w: Vec<u16> = Vec::new();
    if env.netns.is_none() {
        for d in &env.conf.search {
            w.extend(d.encode_utf16());
            w.push(0);
        }
    }
    w.push(0);
    let needed = (w.len() * 2) as u32;
    // SAFETY: the caller's in/out length
    let have = unsafe { len.read_unaligned() };
    // SAFETY: as above
    unsafe { len.write_unaligned(needed) };
    if list.is_null() {
        return ERROR_SUCCESS;
    }
    if have < needed {
        return ERROR_MORE_DATA;
    }
    // SAFETY: the caller's buffer holds at least `needed` bytes
    unsafe {
        std::ptr::copy_nonoverlapping(w.as_ptr().cast::<u8>(), list.cast::<u8>(), w.len() * 2)
    };
    ERROR_SUCCESS
}

fn family_ok(ip: &IpAddr, family: u16) -> bool {
    match ip {
        IpAddr::V4(_) => family != WS_AF_INET6,
        IpAddr::V6(_) => family != WS_AF_INET,
    }
}

/// The server list as a DNS_ADDR_ARRAY, filtered by family (AF_UNSPEC: both), as libresolv.c's
/// res_getservers path builds it; in the namespace the view's gateway alone (patch 0140)
///
/// # Safety
/// `len` is valid; `addrs` is null or holds `*len` bytes.
pub unsafe fn serve_serverlist(env: &Env, family: u16, addrs: *mut u8, len: *mut u32) -> u32 {
    bump(Counter::ListReads);
    let all: Vec<SocketAddr> = match env.netns {
        Some(Some(gw)) if family != WS_AF_INET6 => {
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::from(gw)), 53)]
        }
        Some(_) => return DNS_ERROR_NO_DNS_SERVERS,
        None => env.conf.servers.clone(),
    };
    if all.is_empty() {
        return DNS_ERROR_NO_DNS_SERVERS;
    }
    if addrs.is_null() && family != WS_AF_INET && family != WS_AF_INET6 {
        // SAFETY: the caller's out length
        unsafe { len.write_unaligned((ADDR_ARRAY_HEADER + DNS_ADDR_SIZE * all.len()) as u32) };
        return ERROR_SUCCESS;
    }
    let found: Vec<SocketAddr> = all
        .into_iter()
        .filter(|sa| family_ok(&sa.ip(), family))
        .collect();
    if found.is_empty() {
        return DNS_ERROR_NO_DNS_SERVERS;
    }
    let needed = ADDR_ARRAY_HEADER + DNS_ADDR_SIZE * found.len();
    let mut out = vec![0u8; needed];
    out[0..4].copy_from_slice(&(found.len() as u32).to_le_bytes());
    out[4..8].copy_from_slice(&(found.len() as u32).to_le_bytes());
    for (i, sa) in found.iter().enumerate() {
        let a = &mut out[ADDR_ARRAY_HEADER + DNS_ADDR_SIZE * i..][..DNS_ADDR_SIZE];
        let salen: u32 = match sa {
            SocketAddr::V4(v4) => {
                a[0..2].copy_from_slice(&WS_AF_INET.to_le_bytes());
                a[4..8].copy_from_slice(&v4.ip().octets());
                16
            }
            SocketAddr::V6(v6) => {
                a[0..2].copy_from_slice(&WS_AF_INET6.to_le_bytes());
                a[8..24].copy_from_slice(&v6.ip().octets());
                a[24..28].copy_from_slice(&v6.scope_id().to_le_bytes());
                28
            }
        };
        a[32..36].copy_from_slice(&salen.to_le_bytes());
    }
    // SAFETY: the caller's in/out length
    let have = unsafe { len.read_unaligned() } as usize;
    // SAFETY: as above
    unsafe { len.write_unaligned(needed as u32) };
    if addrs.is_null() {
        return ERROR_SUCCESS;
    }
    if have < needed {
        return ERROR_MORE_DATA;
    }
    // SAFETY: the caller's buffer holds at least `needed` bytes
    unsafe { std::ptr::copy_nonoverlapping(out.as_ptr(), addrs, needed) };
    ERROR_SUCCESS
}

/// Copies the app's NUL-terminated name in, at most MAX_NAME_IN bytes
///
/// # Safety
/// `name` is a NUL-terminated string.
unsafe fn copy_name(name: *const u8) -> Option<Vec<u8>> {
    let mut v = Vec::with_capacity(64);
    for i in 0..=MAX_NAME_IN {
        // SAFETY: within the caller's string, up to its NUL
        let b = unsafe { name.add(i).read() };
        if b == 0 {
            return Some(v);
        }
        v.push(b);
    }
    None
}

pub fn status(f: Fail) -> u32 {
    match f {
        Fail::HostNotFound | Fail::NoData => DNS_ERROR_RCODE_NAME_ERROR,
        Fail::TryAgain => DNS_ERROR_RCODE_SERVER_FAILURE,
        Fail::NoRecovery => DNS_ERROR_RCODE_REFUSED,
    }
}

/// One query: the raw answer into the caller's buffer, its length into `*len`, as res_query wrote
/// them. An answer longer than the buffer is cut after its last whole record that fits, counts
/// lowered and TC set (glibc's res_query could report the full TCP length, past the buffer, which
/// dnsapi.dll then parsed). In the vmmate network
/// namespace no query leaves the engine process: nothing is sent, pExtra's servers included, and the
/// answer is a server failure at once (nothing leaves; patch 0140's C path still sent from
/// host sockets, which only the sandbox profile denied).
///
/// # Safety
/// `name` is a NUL-terminated string, `len` is valid and `buf` holds `*len` bytes.
pub unsafe fn serve_query(
    env: &Env,
    name: *const u8,
    qtype: u16,
    options: u32,
    buf: *mut u8,
    len: *mut u32,
) -> u32 {
    let (n, extra) = PEXTRA.with(|c| c.replace((0, [0; MAX_SERVERS])));
    if name.is_null() || len.is_null() {
        return DNS_ERROR_RCODE_REFUSED;
    }
    // SAFETY: the caller's string
    let Some(name) = (unsafe { copy_name(name) }) else {
        return status(Fail::NoRecovery);
    };
    // SAFETY: the caller's in/out length
    let size = unsafe { len.read_unaligned() } as usize;
    if env.netns.is_some() {
        return status(Fail::TryAgain);
    }
    let servers: Vec<SocketAddr> = if n > 0 {
        extra[..n]
            .iter()
            .map(|&a| SocketAddr::new(IpAddr::V4(Ipv4Addr::from(u32::from_be(a))), env.port))
            .collect()
    } else {
        env.conf
            .servers
            .iter()
            .map(|&s| {
                let mut s = s;
                s.set_port(env.port);
                s
            })
            .collect()
    };
    let opts = Opts {
        tcp_only: options & DNS_QUERY_USE_TCP_ONLY != 0,
        accept_truncated: options & DNS_QUERY_ACCEPT_TRUNCATED_RESPONSE != 0,
        recurse: options & DNS_QUERY_NO_RECURSION == 0,
    };
    match client::query(
        &servers,
        &name,
        qtype,
        opts,
        env.conf.timeout(),
        env.conf.attempts,
    ) {
        Ok(mut ans) => {
            if ans.len() > size {
                match crate::wire::cut(&ans, size) {
                    Some(c) => ans = c,
                    None => return status(Fail::TryAgain),
                }
            }
            if !buf.is_null() {
                // SAFETY: the caller's buffer holds `size` >= ans.len() bytes
                unsafe { std::ptr::copy_nonoverlapping(ans.as_ptr(), buf, ans.len()) };
            }
            // SAFETY: the caller's out length
            unsafe { len.write_unaligned(ans.len() as u32) };
            ERROR_SUCCESS
        }
        Err(f) => status(f),
    }
}

// ---- the entries ----

unsafe extern "C" fn get_searchlist(a: *mut c_void) -> u32 {
    if !enabled() {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(GET_SEARCHLIST, false, a) };
    }
    // SAFETY: dnsapi.dll's get_searchlist_params
    let p = unsafe { &*(a as *const SearchlistParams) };
    // SAFETY: its list and len
    unsafe { serve_searchlist(&Env::live(), p.list, p.len) }
}

unsafe extern "C" fn get_serverlist(a: *mut c_void) -> u32 {
    if !enabled() {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(GET_SERVERLIST, false, a) };
    }
    // SAFETY: dnsapi.dll's get_serverlist_params
    let p = unsafe { &*(a as *const ServerlistParams) };
    // SAFETY: its addrs and len
    unsafe { serve_serverlist(&Env::live(), p.family, p.addrs, p.len) }
}

unsafe extern "C" fn set_serverlist(a: *mut c_void) -> u32 {
    if !enabled() {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(SET_SERVERLIST, false, a) };
    }
    // SAFETY: dnsapi.dll's IP4_ARRAY or null
    unsafe { serve_set_serverlist(a as *const u32) }
}

unsafe extern "C" fn set_serverlist32(a: *mut c_void) -> u32 {
    if !enabled() {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(SET_SERVERLIST, true, a) };
    }
    // SAFETY: the 32-bit caller's IP4_ARRAY or null (the same layout)
    unsafe { serve_set_serverlist(a as *const u32) }
}

unsafe extern "C" fn query(a: *mut c_void) -> u32 {
    if !enabled() {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(QUERY, false, a) };
    }
    // SAFETY: dnsapi.dll's query_params
    let p = unsafe { &*(a as *const QueryParams) };
    // SAFETY: its name, buffer and length
    unsafe { serve_query(&Env::live(), p.name, p.qtype, p.options, p.buf, p.len) }
}

unsafe extern "C" fn get_searchlist32(a: *mut c_void) -> u32 {
    if !enabled() {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(GET_SEARCHLIST, true, a) };
    }
    // SAFETY: the WoW64 get_searchlist block
    let p = unsafe { &*(a as *const SearchlistParams32) };
    // SAFETY: the 32-bit caller's list and len
    unsafe { serve_searchlist(&Env::live(), p32(p.list), p32(p.len)) }
}

unsafe extern "C" fn get_serverlist32(a: *mut c_void) -> u32 {
    if !enabled() {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(GET_SERVERLIST, true, a) };
    }
    // SAFETY: the WoW64 get_serverlist block
    let p = unsafe { &*(a as *const ServerlistParams32) };
    // SAFETY: the 32-bit caller's addrs and len
    unsafe { serve_serverlist(&Env::live(), p.family, p32(p.addrs), p32(p.len)) }
}

unsafe extern "C" fn query32(a: *mut c_void) -> u32 {
    if !enabled() {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(QUERY, true, a) };
    }
    // SAFETY: the WoW64 query block
    let p = unsafe { &*(a as *const QueryParams32) };
    // SAFETY: the 32-bit caller's name, buffer and length
    unsafe {
        serve_query(
            &Env::live(),
            p32(p.name),
            p.qtype,
            p.options,
            p32(p.buf),
            p32(p.len),
        )
    }
}

/// ntdll.so's lookup for 64-bit callers (MemoryWineUnixFuncs)
#[unsafe(no_mangle)]
pub static __wine_unix_call_funcs: [Entry; COUNT] = [
    get_searchlist,
    get_serverlist,
    set_serverlist,
    query,
    get_hostinfo,
];

/// ntdll.so's lookup for 32-bit (WoW64) callers (MemoryWineUnixWow64Funcs)
#[unsafe(no_mangle)]
pub static __wine_unix_call_wow64_funcs: [Entry; COUNT] = [
    get_searchlist32,
    get_serverlist32,
    set_serverlist32,
    query32,
    get_hostinfo32,
];

unsafe extern "C" fn get_hostinfo(a: *mut c_void) -> u32 {
    // SAFETY: forwarded unchanged (Wine 11.20's call; not served here)
    unsafe { fwd(GET_HOSTINFO, false, a) }
}

unsafe extern "C" fn get_hostinfo32(a: *mut c_void) -> u32 {
    // SAFETY: forwarded unchanged
    unsafe { fwd(GET_HOSTINFO, true, a) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn switch_is_on_by_default_and_zero_kills_it() {
        assert!(super::switch_on(None));
        assert!(super::switch_on(Some("1")));
        assert!(super::switch_on(Some("")));
        assert!(!super::switch_on(Some("0")));
    }

    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn tables_have_one_slot_per_known_call() {
        assert_eq!(__wine_unix_call_funcs.len(), FUNC_NAMES.len());
        assert_eq!(__wine_unix_call_wow64_funcs.len(), FUNC_NAMES.len());
        assert_eq!(FUNC_NAMES[GET_HOSTINFO], "unix_get_hostinfo");
        let h = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/glue/check-unix-funcs.py"
        ))
        .unwrap();
        assert!(
            h.contains("pub const FUNC_NAMES"),
            "the checker reads this table"
        );
    }

    #[cfg(not(feature = "test-overrides"))]
    #[test]
    fn release_builds_ignore_the_path_overrides() {
        // SAFETY: no other test reads these variables
        unsafe {
            std::env::set_var("VMMATE_DNSAPI_WINE_SO", "/tmp/evil.so");
            std::env::set_var("VMMATE_DNSAPI_RESOLV_CONF", "/tmp/evil.conf");
        }
        assert_eq!(
            wine_so_path("/lib/wine/x86_64-unix"),
            "/lib/wine/x86_64-unix/dnsapi_wine.so"
        );
        assert_eq!(crate::conf::resolver_path(), "/etc/resolv.conf");
    }

    #[test]
    fn layouts_match_wine_11_18() {
        assert_eq!(
            (
                offset_of!(QueryParams, qtype),
                offset_of!(QueryParams, options)
            ),
            (8, 12)
        );
        assert_eq!(
            (
                offset_of!(QueryParams, buf),
                offset_of!(QueryParams, len),
                size_of::<QueryParams>()
            ),
            (16, 24, 32)
        );
        assert_eq!(
            (
                offset_of!(ServerlistParams, addrs),
                offset_of!(ServerlistParams, len)
            ),
            (8, 16)
        );
        assert_eq!(
            (
                offset_of!(QueryParams32, qtype),
                offset_of!(QueryParams32, options)
            ),
            (4, 8)
        );
        assert_eq!(
            (
                offset_of!(QueryParams32, buf),
                offset_of!(QueryParams32, len),
                size_of::<QueryParams32>()
            ),
            (12, 16, 20)
        );
        assert_eq!(
            (
                offset_of!(ServerlistParams32, addrs),
                offset_of!(ServerlistParams32, len)
            ),
            (4, 8)
        );
        assert_eq!(size_of::<SearchlistParams32>(), 8);
    }

    fn env(conf: &[u8], netns: Netns) -> Env {
        Env {
            conf: Arc::new(conf::parse(conf, None)),
            netns,
            port: 53,
        }
    }

    #[test]
    fn searchlist_sizes_and_strings() {
        let e = env(b"search a.example bb.example\n", None);
        let mut len = 0u32;
        assert_eq!(
            // SAFETY: a valid length, no list
            unsafe { serve_searchlist(&e, std::ptr::null_mut(), &mut len) },
            ERROR_SUCCESS
        );
        assert_eq!(len, (10 + 11 + 1) * 2);
        let mut small = [0u16; 4];
        let mut l2 = 8u32;
        assert_eq!(
            // SAFETY: an 8-byte list
            unsafe { serve_searchlist(&e, small.as_mut_ptr(), &mut l2) },
            ERROR_MORE_DATA
        );
        assert_eq!(l2, len);
        let mut w = vec![0xffffu16; 22];
        let mut l3 = 44u32;
        assert_eq!(
            // SAFETY: a 44-byte list
            unsafe { serve_searchlist(&e, w.as_mut_ptr(), &mut l3) },
            ERROR_SUCCESS
        );
        let s = String::from_utf16(&w).unwrap();
        assert_eq!(s, "a.example\0bb.example\0\0");
        let ns = env(b"search a.example\n", Some(Some([192, 0, 2, 1])));
        let mut l4 = 2u32;
        let mut one = [0xffffu16; 1];
        assert_eq!(
            // SAFETY: a 2-byte list
            unsafe { serve_searchlist(&ns, one.as_mut_ptr(), &mut l4) },
            ERROR_SUCCESS
        );
        assert_eq!(
            (l4, one[0]),
            (2, 0),
            "the namespace shows no host search domains"
        );
    }

    #[test]
    fn serverlist_filters_and_lays_out_dns_addr_array() {
        let e = env(b"nameserver 10.0.0.1\nnameserver 2001:db8::1\n", None);
        let mut len = 0u32;
        assert_eq!(
            // SAFETY: a valid length, no buffer
            unsafe { serve_serverlist(&e, 0, std::ptr::null_mut(), &mut len) },
            ERROR_SUCCESS
        );
        assert_eq!(len as usize, ADDR_ARRAY_HEADER + 2 * DNS_ADDR_SIZE);
        let mut l4 = 0u32;
        assert_eq!(
            // SAFETY: as above
            unsafe { serve_serverlist(&e, WS_AF_INET, std::ptr::null_mut(), &mut l4) },
            ERROR_SUCCESS
        );
        assert_eq!(l4 as usize, ADDR_ARRAY_HEADER + DNS_ADDR_SIZE);
        let mut buf = vec![0xaau8; 200];
        let mut l = 200u32;
        assert_eq!(
            // SAFETY: a 200-byte buffer
            unsafe { serve_serverlist(&e, 0, buf.as_mut_ptr(), &mut l) },
            ERROR_SUCCESS
        );
        assert_eq!(&buf[0..8], &[2, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(&buf[32..34], &[2, 0]);
        assert_eq!(&buf[36..40], &[10, 0, 0, 1]);
        assert_eq!(&buf[64..68], &[16, 0, 0, 0]);
        assert_eq!(&buf[96..98], &[23, 0]);
        assert_eq!(
            &buf[104..120],
            &"2001:db8::1"
                .parse::<std::net::Ipv6Addr>()
                .unwrap()
                .octets()
        );
        assert_eq!(&buf[128..132], &[28, 0, 0, 0]);
        assert_eq!(
            &buf[120..124],
            &[0, 0, 0, 0],
            "a global address has no scope"
        );
        let ll = env(b"nameserver fe80::53%7\n", None);
        let mut l7 = 200u32;
        assert_eq!(
            // SAFETY: the 200-byte buffer
            unsafe { serve_serverlist(&ll, WS_AF_INET6, buf.as_mut_ptr(), &mut l7) },
            ERROR_SUCCESS
        );
        assert_eq!(
            &buf[56..60],
            &[7, 0, 0, 0],
            "sin6_scope_id carries the server's scope"
        );
        assert_eq!(buf[160], 0xaa, "nothing written past the array");
        let mut l6 = 10u32;
        assert_eq!(
            // SAFETY: the buffer, a too-short length
            unsafe { serve_serverlist(&e, WS_AF_INET6, buf.as_mut_ptr(), &mut l6) },
            ERROR_MORE_DATA
        );
        assert_eq!(l6 as usize, ADDR_ARRAY_HEADER + DNS_ADDR_SIZE);
        let v4only = env(b"nameserver 10.0.0.1\n", None);
        assert_eq!(
            // SAFETY: as above
            unsafe { serve_serverlist(&v4only, WS_AF_INET6, std::ptr::null_mut(), &mut l6) },
            DNS_ERROR_NO_DNS_SERVERS
        );
    }

    #[test]
    fn serverlist_in_the_namespace_is_the_view() {
        let e = env(b"nameserver 10.0.0.1\n", Some(Some([192, 0, 2, 1])));
        let mut buf = [0u8; 96];
        let mut l = 96u32;
        assert_eq!(
            // SAFETY: a 96-byte buffer
            unsafe { serve_serverlist(&e, 0, buf.as_mut_ptr(), &mut l) },
            ERROR_SUCCESS
        );
        assert_eq!((l, &buf[36..40]), (96, &[192u8, 0, 2, 1][..]));
        assert_eq!(
            // SAFETY: as above
            unsafe { serve_serverlist(&e, WS_AF_INET6, buf.as_mut_ptr(), &mut l) },
            DNS_ERROR_NO_DNS_SERVERS
        );
        let none = env(b"nameserver 10.0.0.1\n", Some(None));
        assert_eq!(
            // SAFETY: as above
            unsafe { serve_serverlist(&none, 0, buf.as_mut_ptr(), &mut l) },
            DNS_ERROR_NO_DNS_SERVERS
        );
    }

    #[test]
    fn pextra_applies_to_one_query_on_its_thread() {
        let arr = [
            2u32,
            u32::from_ne_bytes([127, 0, 0, 1]),
            u32::from_ne_bytes([127, 0, 0, 2]),
        ];
        // SAFETY: a two-entry IP4_ARRAY
        unsafe { serve_set_serverlist(arr.as_ptr()) };
        assert_eq!(PEXTRA.with(Cell::get).0, 2);
        std::thread::spawn(|| assert_eq!(PEXTRA.with(Cell::get).0, 0))
            .join()
            .unwrap();
        let e = env(b"", None);
        let mut len = 512u32;
        let mut buf = [0u8; 512];
        // SAFETY: a bad name stops before the network; the slot is taken all the same
        let r = unsafe {
            serve_query(
                &e,
                c"a..b".as_ptr().cast(),
                1,
                0,
                buf.as_mut_ptr(),
                &mut len,
            )
        };
        assert_eq!(r, DNS_ERROR_RCODE_REFUSED);
        assert_eq!(PEXTRA.with(Cell::get).0, 0);
        // SAFETY: null clears the slot
        unsafe { serve_set_serverlist(std::ptr::null()) };
        assert_eq!(PEXTRA.with(Cell::get).0, 0);
    }

    #[test]
    fn query_without_servers_in_the_namespace_fails_like_a_denied_socket() {
        let e = env(b"", Some(None));
        let mut len = 512u32;
        let mut buf = [0u8; 512];
        // SAFETY: a valid name, buffer and length
        let r = unsafe {
            serve_query(
                &e,
                c"example.com".as_ptr().cast(),
                1,
                0,
                buf.as_mut_ptr(),
                &mut len,
            )
        };
        assert_eq!((r, len), (DNS_ERROR_RCODE_SERVER_FAILURE, 512));
        let long = vec![b'a'; MAX_NAME_IN + 10]
            .into_iter()
            .chain([0])
            .collect::<Vec<u8>>();
        // SAFETY: as above
        let r = unsafe { serve_query(&e, long.as_ptr(), 1, 0, buf.as_mut_ptr(), &mut len) };
        assert_eq!(r, DNS_ERROR_RCODE_REFUSED);
    }
}
