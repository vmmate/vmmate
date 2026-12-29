//! DNS records of any type from the Mac's own resolver (mDNSResponder, `DNSServiceQueryRecord`
//! in libSystem): the DNS proxy's path for everything but A/AAAA (docs/designs/network.md
//! "DNS"). mDNSResponder does the network I/O with the person's DNS configuration (VPN split
//! DNS, encrypted DNS profiles), so the broker never sends DNS packets itself and never learns
//! or reaches the LAN's resolver. Only names that are not local-only ever get here
//! (`addr::local_only_name`): no multicast DNS, no local network prompt.

use std::ffi::{CString, c_char, c_void};
use std::time::{Duration, Instant};

use super::wire::Rr;

type DNSServiceRef = *mut c_void;

const FLAGS_MORE_COMING: u32 = 0x1;
const FLAGS_ADD: u32 = 0x2;
const FLAGS_TIMEOUT: u32 = 0x10000;
const ERR_NO_SUCH_NAME: i32 = -65538;
const ERR_NO_SUCH_RECORD: i32 = -65554;

type Reply = extern "C" fn(
    DNSServiceRef,
    u32,
    u32,
    i32,
    *const c_char,
    u16,
    u16,
    u16,
    *const c_void,
    u32,
    *mut c_void,
);

unsafe extern "C" {
    fn DNSServiceQueryRecord(
        sd: *mut DNSServiceRef,
        flags: u32,
        interface: u32,
        fullname: *const c_char,
        rrtype: u16,
        rrclass: u16,
        callback: Reply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefSockFD(sd: DNSServiceRef) -> i32;
    fn DNSServiceProcessResult(sd: DNSServiceRef) -> i32;
    fn DNSServiceRefDeallocate(sd: DNSServiceRef);
}

/// What a lookup found.
#[derive(Debug, Default)]
pub struct Found {
    pub records: Vec<Rr>,
    /// The name does not exist (NXDOMAIN), as opposed to no record of the type (NODATA).
    pub no_name: bool,
    /// The resolver failed or timed out.
    pub failed: bool,
}

struct Ctx {
    want: u16,
    found: Found,
    done: bool,
}

extern "C" fn on_reply(
    _sd: DNSServiceRef,
    flags: u32,
    _iface: u32,
    err: i32,
    _name: *const c_char,
    rrtype: u16,
    _rrclass: u16,
    rdlen: u16,
    rdata: *const c_void,
    ttl: u32,
    ctx: *mut c_void,
) {
    // SAFETY: ctx is the &mut Ctx `query` passed for this call's duration.
    let c = unsafe { &mut *ctx.cast::<Ctx>() };
    match err {
        0 => {
            if flags & FLAGS_ADD != 0
                && rrtype == c.want
                && c.found.records.len() < 64
                && !rdata.is_null()
            {
                // SAFETY: mDNSResponder passes rdlen bytes at rdata for this callback.
                let b = unsafe { std::slice::from_raw_parts(rdata.cast::<u8>(), rdlen as usize) };
                c.found.records.push(Rr {
                    rtype: rrtype,
                    ttl: ttl.min(3600),
                    rdata: b.to_vec(),
                });
            }
        }
        ERR_NO_SUCH_NAME => c.found.no_name = true,
        ERR_NO_SUCH_RECORD => {}
        _ => c.found.failed = true,
    }
    if flags & FLAGS_MORE_COMING == 0 {
        c.done = true;
    }
}

/// Records of `rrtype` (class IN) for `name`, waiting at most `timeout`.
pub fn query(name: &str, rrtype: u16, timeout: Duration) -> Found {
    let Ok(cname) = CString::new(name) else {
        return Found {
            failed: true,
            ..Found::default()
        };
    };
    let mut ctx = Ctx {
        want: rrtype,
        found: Found::default(),
        done: false,
    };
    let mut sd: DNSServiceRef = std::ptr::null_mut();
    // SAFETY: a valid out pointer, NUL-terminated name, our callback and a context that
    // outlives the ref (deallocated below before ctx goes).
    let err = unsafe {
        DNSServiceQueryRecord(
            &mut sd,
            FLAGS_TIMEOUT,
            0,
            cname.as_ptr(),
            rrtype,
            1,
            on_reply,
            (&raw mut ctx).cast(),
        )
    };
    if err != 0 || sd.is_null() {
        return Found {
            failed: true,
            ..Found::default()
        };
    }
    let t0 = Instant::now();
    // SAFETY: sd is a live ref until DNSServiceRefDeallocate.
    let fd = unsafe { DNSServiceRefSockFD(sd) };
    while !ctx.done {
        let left = timeout.saturating_sub(t0.elapsed());
        if left.is_zero() || fd < 0 {
            ctx.found.failed = ctx.found.records.is_empty();
            break;
        }
        let mut p = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd on our stack.
        let n = unsafe {
            libc::poll(
                &mut p,
                1,
                left.as_millis().clamp(1, i32::MAX as u128) as i32,
            )
        };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            ctx.found.failed = true;
            break;
        }
        if n == 0 {
            continue;
        }
        // SAFETY: sd is live; the callback writes only through ctx.
        if unsafe { DNSServiceProcessResult(sd) } != 0 {
            ctx.found.failed = ctx.found.records.is_empty();
            break;
        }
    }
    // SAFETY: sd came from DNSServiceQueryRecord and is released once.
    unsafe { DNSServiceRefDeallocate(sd) };
    ctx.found
}
