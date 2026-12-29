// The scm_svcctl fuzz body: svcctl calls through svcctl::call on a service control manager
// with an in-memory service table (own-process services, the hosted ones, drivers, a
// dependency) and a host that records nothing and never blocks. The input is a sequence
// of calls: opnum, a context-handle selector, a client (association) selector and raw
// stub bytes; the selected handle (from the ones earlier replies returned) is put in front
// of the stub, so calls reach past the handle check. Checked: no panic, and every [out]
// buffer the client sized (QueryServiceObjectSecurity, EnumDependentServicesW,
// EnumServicesStatusW/ExW, QueryServiceConfig2W, QueryServiceStatusEx) is no larger than
// the size asked for, with every string an enumeration returns inside it;
// GetServiceDisplayNameW/KeyNameW return at most cch + 1 characters. GetNotifyResults
// (opnum 48) is left out: it waits up to a second for a status change by design.
// Returns how many calls succeeded.

use std::sync::Arc;
use vmmate_svchost::ndr::{Ctx, Reader, Writer, w};
use vmmate_svchost::pdu::Reply;
use vmmate_svchost::scm::{
    self, Config, Host, ProcId, SC_MANAGER_ALL_ACCESS, SERVICE_ALL_ACCESS, Scm, Service, Timeouts,
};
use vmmate_svchost::svcctl;

struct Quiet;

impl Host for Quiet {
    fn spawn(&self, proc: ProcId, _: &[u16], _: bool, _: u16) -> Result<u32, u32> {
        Ok(100 + proc)
    }
    fn control(&self, _: ProcId, _: &[u16], _: u32, _: &[u8]) -> Result<u32, u32> {
        Ok(0)
    }
    fn alive(&self, _: ProcId) -> bool {
        true
    }
    fn terminate(&self, _: ProcId) {}
    fn terminate_after(&self, _: ProcId, _: u32) {}
    fn forget(&self, _: ProcId) {}
    fn save(&self, _: &Service) -> u32 {
        0
    }
    fn delete(&self, _: &[u16]) {}
    fn winedevice_path(&self, _: bool) -> Vec<u16> {
        w("C:\\windows\\system32\\winedevice.exe")
    }
    fn image_is_32bit(&self, _: &[u16]) -> Option<bool> {
        Some(false)
    }
    fn image_machine(&self, _: &[u16]) -> Option<u16> {
        None
    }
    fn command_line(&self, path: &[u16], _: bool) -> Vec<u16> {
        path.to_vec()
    }
    fn run_async(&self, _: Box<dyn FnOnce() + Send>) {}
    fn self_pid(&self) -> u32 {
        42
    }
}

fn service(name: &str, ty: u32, start: u32, deps: &[&str]) -> Service {
    Service::new(
        w(name),
        Config {
            service_type: ty,
            start_type: start,
            binary_path: Some(w(&format!("C:\\windows\\system32\\{name}.exe"))),
            display_name: Some(w(&format!("{name} display"))),
            depend_services: deps.iter().map(|d| w(d)).collect(),
            group: (ty == scm::SERVICE_KERNEL_DRIVER).then(|| w("System Bus Extender")),
            ..Default::default()
        },
    )
}

fn table() -> Vec<Service> {
    let own = scm::SERVICE_WIN32_OWN_PROCESS;
    let drv = scm::SERVICE_KERNEL_DRIVER;
    vec![
        service("Eventlog", own, scm::SERVICE_DEMAND_START, &[]),
        service("RpcSs", own, scm::SERVICE_DEMAND_START, &[]),
        service("PlugPlay", own, scm::SERVICE_DEMAND_START, &[]),
        service("Spooler", own, scm::SERVICE_AUTO_START, &["RpcSs"]),
        service(
            "Shared",
            scm::SERVICE_WIN32_SHARE_PROCESS,
            scm::SERVICE_DEMAND_START,
            &[],
        ),
        service("Off", own, scm::SERVICE_DISABLED, &[]),
        service("MountMgr", drv, scm::SERVICE_BOOT_START, &[]),
        service("winehid", drv, scm::SERVICE_DEMAND_START, &[]),
    ]
}

/// Context handles a reply returns, by opnum (where the reply puts them).
fn harvest(op: u16, reply: &[u8], handles: &mut Vec<Ctx>) {
    let mut r = Reader::new(reply);
    let h = match op {
        3 | 15 | 16 => r.ctx(),
        12 | 45 => r
            .ptr()
            .and_then(|t| if t { r.u32().map(|_| ()) } else { Ok(()) })
            .and_then(|_| r.ctx()),
        47 => r.guid().and_then(|_| r.u32()).and_then(|_| r.ctx()),
        _ => return,
    };
    if let Ok(h) = h
        && h.uuid != [0; 16]
        && handles.len() < 64
    {
        handles.push(h);
    }
}

/// The client-sized [out] buffers: the request's size against the reply's conformant
/// array; enumeration entries' string offsets inside it.
fn check_sizes(op: u16, stub: &[u8], reply: &[u8]) {
    let mut q = Reader::new(stub);
    let size = match op {
        4 => q.ctx().and_then(|_| q.u32()).and_then(|_| q.u32()),
        13 => q.ctx().and_then(|_| q.u32()).and_then(|_| q.u32()),
        14 => q
            .ctx()
            .and_then(|_| q.u32())
            .and_then(|_| q.u32())
            .and_then(|_| q.u32()),
        39 => q.ctx().and_then(|_| q.u32()).and_then(|_| q.u32()),
        40 => q.ctx().and_then(|_| q.u16()).and_then(|_| q.u32()),
        42 => q
            .ctx()
            .and_then(|_| q.u16())
            .and_then(|_| q.u32())
            .and_then(|_| q.u32())
            .and_then(|_| q.u32()),
        20 | 21 => {
            let Ok(cch) = q.ctx().and_then(|_| q.wstr()).and_then(|_| q.u32()) else {
                return;
            };
            let actual = le32(reply, 8).expect("string counts");
            assert!(
                u64::from(actual) <= u64::from(cch) + 1,
                "name of {actual} > cch {cch} + 1"
            );
            return;
        }
        _ => return,
    };
    let size = size.expect("a reply to a request whose size did not parse");
    let n = le32(reply, 0).expect("conformant count");
    assert!(
        n <= size,
        "opnum {op}: {n}-byte buffer for a {size}-byte request"
    );
    let buf = reply
        .get(4..4 + n as usize)
        .expect("buffer inside the reply");
    if matches!(op, 13 | 14 | 42) {
        // buffer, needed, returned (aligned from the start of the reply)
        let mut t = Reader::new(reply);
        let (_, _, Ok(count)) = (t.conformant_bytes(), t.u32(), t.u32()) else {
            panic!("enumeration reply tail");
        };
        let fixed = if op == 42 { 44 } else { 36 };
        assert!(
            count as usize * fixed <= buf.len(),
            "{count} entries in {} bytes",
            buf.len()
        );
        for i in 0..count as usize {
            for f in 0..2 {
                let off = le32(buf, i * fixed + 4 * f).unwrap() as usize;
                if f == 1 && off == 0 {
                    continue;
                }
                let s = buf.get(off..).expect("string offset inside the buffer");
                assert!(
                    s.as_chunks::<2>().0.contains(&[0, 0]),
                    "string at {off} not terminated inside the buffer"
                );
            }
        }
    }
}

fn call(scm: &Arc<Scm<Quiet>>, assoc: u32, op: u16, stub: &[u8]) -> Option<Vec<u8>> {
    match svcctl::call(scm, assoc, op, stub, &|| false) {
        Reply::Ok(v) => Some(v),
        Reply::Fault(_) => None,
    }
}

pub fn run(data: &[u8]) -> usize {
    let scm = Scm::new(
        Quiet,
        table(),
        0x766d_6d00_5343_4d00,
        Timeouts {
            pipe_ms: 0,
            kill_ms: 0,
            autostart_delay_ms: 0,
        },
    );
    let mut handles = Vec::new();
    // Each client opens the manager and Spooler with full access first.
    for assoc in [1, 2] {
        let mut m = Writer::new();
        m.ptr(false);
        m.ptr(false);
        m.u32(SC_MANAGER_ALL_ACCESS);
        let reply = call(&scm, assoc, 15, &m.buf).expect("OpenSCManagerW");
        harvest(15, &reply, &mut handles);
        let mut o = Writer::new();
        o.ctx(handles.last().unwrap());
        o.wstr(&w("Spooler"));
        o.u32(SERVICE_ALL_ACCESS);
        let reply = call(&scm, assoc, 16, &o.buf).expect("OpenServiceW");
        harvest(16, &reply, &mut handles);
    }
    let mut src = Src::new(data);
    let mut ok = 0;
    while !src.done() {
        let op = u16::from(src.u8()) % 52;
        let sel = src.u8();
        let assoc = 1 + u32::from(src.u8() & 1);
        let len = usize::from(src.u16() % 1024);
        let raw = src.take(len);
        if op == 48 {
            continue;
        }
        let mut stub = Writer::new();
        if sel < 0xf0 && op != 15 && !handles.is_empty() {
            stub.ctx(&handles[sel as usize % handles.len()]);
        }
        stub.bytes(raw);
        if let Some(reply) = call(&scm, assoc, op, &stub.buf) {
            ok += 1;
            check_sizes(op, &stub.buf, &reply);
            harvest(op, &reply, &mut handles);
        }
    }
    ok
}

/// One fuzz input record: opnum, handle selector, client, stub length, stub.
#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
fn rec(out: &mut Vec<u8>, op: u8, sel: u8, assoc: u8, stub: &[u8]) {
    out.extend_from_slice(&[op, sel, assoc]);
    out.extend_from_slice(&(stub.len() as u16).to_le_bytes());
    out.extend_from_slice(stub);
}

/// Seeds: Wine's sechost call sequences built with the NDR writer (after the handle the
/// body puts in front): enumerate with a small and a large buffer, query and change the
/// configuration, start, control, dependents, display and key names, create and delete a
/// service, status, a notification registration and the security stubs.
#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
pub fn seeds() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let st = |f: &dyn Fn(&mut Writer)| {
        let mut wr = Writer::new();
        // the body's handle takes 20 bytes: keep the stub aligned as if it followed one
        wr.bytes(&[0; 20]);
        f(&mut wr);
        wr.buf[20..].to_vec()
    };
    // enumerate: small buffer (ERROR_MORE_DATA), then a big one; Ex with a group
    let mut s = Vec::new();
    for size in [16u32, 4096] {
        rec(
            &mut s,
            14,
            0,
            0,
            &st(&|wr| {
                wr.u32(0x3b);
                wr.u32(3);
                wr.u32(size);
                wr.ptr(true);
                wr.u32(0);
            }),
        );
    }
    rec(
        &mut s,
        42,
        0,
        0,
        &st(&|wr| {
            wr.bytes(&[0, 0]);
            wr.u32(0x3b);
            wr.u32(3);
            wr.u32(4096);
            wr.ptr(false);
            wr.ptr(true);
            wr.wstr(&w("System Bus Extender"));
        }),
    );
    rec(
        &mut s,
        13,
        1,
        0,
        &st(&|wr| {
            wr.u32(3);
            wr.u32(4096);
        }),
    );
    out.push(s);
    // query config, config2 (description), status ex, change config, start, control
    let mut s = Vec::new();
    rec(&mut s, 17, 1, 0, &st(&|wr| wr.u32(4096)));
    rec(
        &mut s,
        37,
        1,
        0,
        &st(&|wr| {
            wr.u32(1);
            wr.u32(1);
            wr.ptr(true);
            wr.ptr(true);
            wr.wstr(&w("prints"));
        }),
    );
    rec(
        &mut s,
        39,
        1,
        0,
        &st(&|wr| {
            wr.u32(1);
            wr.u32(256);
        }),
    );
    rec(
        &mut s,
        40,
        1,
        0,
        &st(&|wr| {
            wr.bytes(&[0, 0]);
            wr.u32(36);
        }),
    );
    rec(
        &mut s,
        11,
        1,
        0,
        &st(&|wr| {
            wr.u32(scm::SERVICE_NO_CHANGE);
            wr.u32(scm::SERVICE_DEMAND_START);
            wr.u32(scm::SERVICE_NO_CHANGE);
            wr.ptr(false);
            wr.ptr(false);
            wr.ptr(false);
            wr.ptr(true);
            wr.conformant_bytes(&[b'R', 0, b'p', 0, b'c', 0, b'S', 0, b's', 0, 0, 0, 0, 0]);
            wr.u32(14);
            wr.ptr(false);
            wr.ptr(false);
            wr.u32(0);
            wr.ptr(false);
        }),
    );
    rec(
        &mut s,
        19,
        1,
        0,
        &st(&|wr| {
            wr.u32(1);
            wr.ptr(true);
            wr.u32(1);
            wr.ptr(true);
            wr.wstr(&w("-arg"));
        }),
    );
    rec(
        &mut s,
        1,
        1,
        0,
        &st(&|wr| wr.u32(scm::SERVICE_CONTROL_INTERROGATE)),
    );
    rec(&mut s, 6, 1, 0, &[]);
    rec(
        &mut s,
        47,
        1,
        0,
        &st(&|wr| {
            wr.u32(2);
            wr.u32(2);
            wr.ptr(true);
            wr.u64(1);
            wr.u32(0x7f);
            wr.bytes(&[0; 32]);
            for _ in 0..11 {
                wr.u32(0);
            }
            wr.u32(0);
            wr.ptr(false);
            wr.guid(&[1; 16]);
        }),
    );
    rec(&mut s, 49, 4, 0, &[]);
    out.push(s);
    // names, create, delete, lock, security
    let mut s = Vec::new();
    rec(
        &mut s,
        20,
        0,
        0,
        &st(&|wr| {
            wr.wstr(&w("Spooler"));
            wr.u32(4);
        }),
    );
    rec(
        &mut s,
        21,
        0,
        0,
        &st(&|wr| {
            wr.wstr(&w("Spooler display"));
            wr.u32(64);
        }),
    );
    rec(
        &mut s,
        12,
        0,
        0,
        &st(&|wr| {
            wr.wstr(&w("Fuzzed"));
            wr.ptr(true);
            wr.wstr(&w("Fuzzed service"));
            wr.u32(SERVICE_ALL_ACCESS);
            wr.u32(scm::SERVICE_WIN32_OWN_PROCESS);
            wr.u32(scm::SERVICE_DEMAND_START);
            wr.u32(1);
            wr.wstr(&w("C:\\fuzzed.exe"));
            wr.ptr(false);
            wr.ptr(false);
            wr.ptr(false);
            wr.u32(0);
            wr.ptr(false);
            wr.ptr(false);
            wr.u32(0);
        }),
    );
    rec(&mut s, 2, 4, 0, &[]);
    rec(&mut s, 3, 0, 0, &[]);
    rec(&mut s, 18, 0, 0, &st(&|wr| wr.u32(64)));
    rec(
        &mut s,
        4,
        1,
        0,
        &st(&|wr| {
            wr.u32(4);
            wr.u32(64);
        }),
    );
    rec(&mut s, 0, 1, 1, &[]);
    out.push(s);
    out
}
