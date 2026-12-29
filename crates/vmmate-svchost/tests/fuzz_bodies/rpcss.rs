// The rpcss fuzz body: the irpcss, irot and epm servers (rpcss::Rpcss::call), plugplay
// (plugplay::PlugPlay::call) and the endpoint mapper's tower parser (rpcss::tower_key) on
// one shared state, as two clients would reach them. The input is a sequence of calls:
// target, opnum, client, a selector for the context handle or ROT cookie an earlier reply
// returned (put in front of the stub), and raw stub bytes; target 4 parses the bytes as a
// tower and runs down a client. Checked: no panic; ept_map returns at most max_towers
// towers and no more than it found; a parsed tower has its interface and syntax floors
// and one protocol per further floor. get_event never blocks here (poll 0, client gone).
// Returns how many calls succeeded.

use std::time::Duration;
use vmmate_svchost::ndr::{Ctx, Reader, Writer};
use vmmate_svchost::pdu::{IfaceId, Reply};
use vmmate_svchost::plugplay::PlugPlay;
use vmmate_svchost::rpcss::{self, EPM, IROT, IRPCSS, Rpcss};

const IFACES: [IfaceId; 3] = [IRPCSS, IROT, EPM];

pub fn run(data: &[u8]) -> usize {
    let rpcss = Rpcss::new(0x766d_6d00_7270_6300);
    let pnp = PlugPlay::new(0x766d_6d00_706e_7000, Duration::ZERO);
    let mut handles: Vec<Ctx> = Vec::new();
    let mut cookies: Vec<u32> = Vec::new();
    let mut src = Src::new(data);
    let mut ok = 0;
    while !src.done() {
        let target = src.u8() % 5;
        let op = u16::from(src.u8() % 8);
        let assoc = 1 + u32::from(src.u8() & 1);
        let sel = src.u8();
        let len = usize::from(src.u16() % 2048);
        let raw = src.take(len);
        if target == 4 {
            if let Some(k) = rpcss::tower_key(raw) {
                let floors = u16::from_le_bytes([raw[0], raw[1]]) as usize;
                assert!(
                    k.protocols.len() + 2 <= floors,
                    "more protocols than floors"
                );
            }
            if op & 1 != 0 {
                rpcss.rundown(assoc);
                pnp.rundown(assoc);
            }
            continue;
        }
        let mut stub = Writer::new();
        if sel < 0xf0 {
            match (target, op) {
                (3, 1 | 2) if !handles.is_empty() => {
                    stub.ctx(&handles[sel as usize % handles.len()]);
                }
                (1, 1 | 4) if !cookies.is_empty() => {
                    stub.u32(cookies[sel as usize % cookies.len()]);
                }
                _ => {}
            }
        }
        stub.bytes(raw);
        let reply = if target == 3 {
            pnp.call(assoc, op, &stub.buf, &|| false)
        } else {
            rpcss.call(&IFACES[target as usize], assoc, op, &stub.buf)
        };
        let Reply::Ok(reply) = reply else {
            continue;
        };
        ok += 1;
        let mut r = Reader::new(&reply);
        match (target, op) {
            (3, 0) => {
                if let Ok(h) = r.ctx()
                    && handles.len() < 64
                {
                    handles.push(h);
                }
            }
            (1, 0) => {
                if let Ok(c) = r.u32()
                    && c != 0
                    && cookies.len() < 64
                {
                    cookies.push(c);
                }
            }
            (2, 3) => {
                let mut q = Reader::new(&stub.buf);
                let max = (|| {
                    if q.ptr()? {
                        q.guid()?;
                    }
                    if q.ptr()? {
                        q.u32()?;
                        let n = q.u32()?;
                        q.bytes(n as usize)?;
                    }
                    q.ctx()?;
                    q.u32()
                })()
                .expect("ept_map request that the server parsed");
                let (_, Ok(found), Ok(max_out), Ok(_), Ok(n)) =
                    (r.ctx(), r.u32(), r.u32(), r.u32(), r.u32())
                else {
                    panic!("ept_map reply header");
                };
                assert_eq!(max_out, max);
                assert!(
                    n <= max && n <= found,
                    "{n} towers, max {max}, found {found}"
                );
            }
            _ => {}
        }
    }
    ok
}

/// One fuzz input record: target, opnum, client, selector, stub length, stub.
#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
fn rec(out: &mut Vec<u8>, target: u8, op: u8, assoc: u8, sel: u8, stub: &[u8]) {
    out.extend_from_slice(&[target, op, assoc, sel]);
    out.extend_from_slice(&(stub.len() as u16).to_le_bytes());
    out.extend_from_slice(stub);
}

/// A protocol tower as rpcrt4's TowerConstruct builds it: interface, NDR 2.0, protocols.
#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
fn tower(iface: &IfaceId, protocols: &[(u8, &[u8])]) -> Vec<u8> {
    let mut t = Vec::new();
    t.extend_from_slice(&(2 + protocols.len() as u16).to_le_bytes());
    let mut floor = |lhs: &[u8], rhs: &[u8]| {
        t.extend_from_slice(&(lhs.len() as u16).to_le_bytes());
        t.extend_from_slice(lhs);
        t.extend_from_slice(&(rhs.len() as u16).to_le_bytes());
        t.extend_from_slice(rhs);
    };
    let mut l = vec![0x0d];
    l.extend_from_slice(&iface.uuid);
    l.extend_from_slice(&iface.major.to_le_bytes());
    floor(&l, &iface.minor.to_le_bytes());
    let mut l = vec![0x0d];
    l.extend_from_slice(&vmmate_svchost::pdu::NDR20);
    l.extend_from_slice(&2u16.to_le_bytes());
    floor(&l, &[0, 0]);
    for (id, rhs) in protocols {
        floor(&[*id], rhs);
    }
    t
}

#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
fn blob(wr: &mut Writer, b: &[u8]) {
    wr.u32(b.len() as u32);
    wr.u32(b.len() as u32);
    wr.bytes(b);
}

/// Seeds: class registration and lookup, the running object table, endpoint-map insert,
/// map and delete with named-pipe and ncalrpc towers, plugplay listeners and events.
#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
pub fn seeds() -> Vec<Vec<u8>> {
    let np = tower(
        &EPM,
        &[
            (0x0b, &[0, 0]),
            (0x0f, b"\\pipe\\epmapper\0"),
            (0x11, b"\0"),
        ],
    );
    let lrpc = tower(&IROT, &[(0x0c, &[0, 0]), (0x10, b"irot\0")]);
    let mut out = Vec::new();
    // irpcss: register, get, thread id, revoke
    let mut s = Vec::new();
    let mut wr = Writer::new();
    wr.guid(&[5; 16]);
    wr.u32(1);
    wr.ptr(true);
    blob(&mut wr, b"MEOW objref");
    rec(&mut s, 0, 0, 0, 0xff, &wr.buf);
    let mut wr = Writer::new();
    wr.guid(&[5; 16]);
    rec(&mut s, 0, 2, 0, 0xff, &wr.buf);
    rec(&mut s, 0, 3, 1, 0xff, &[]);
    rec(&mut s, 0, 1, 0, 0xff, &1u32.to_le_bytes());
    out.push(s);
    // irot: register, running, get, change time, enum, revoke
    let mut s = Vec::new();
    let mut wr = Writer::new();
    blob(&mut wr, b"moniker-data");
    blob(&mut wr, b"object");
    blob(&mut wr, b"moniker");
    wr.u32(1);
    wr.u32(2);
    wr.u32(1);
    rec(&mut s, 1, 0, 0, 0xff, &wr.buf);
    let mut wr = Writer::new();
    blob(&mut wr, b"moniker-data");
    for op in [2, 3, 5] {
        rec(&mut s, 1, op, 0, 0xff, &wr.buf);
    }
    let mut wr = Writer::new();
    wr.u32(7);
    wr.u32(8);
    rec(&mut s, 1, 4, 0, 0, &wr.buf);
    rec(&mut s, 1, 6, 1, 0xff, &[]);
    let mut wr = Writer::new();
    wr.ctx(&Ctx::NULL);
    rec(&mut s, 1, 1, 0, 0, &wr.buf[..]);
    out.push(s);
    // epm: insert, map, delete; towers on their own
    let mut s = Vec::new();
    let entries = |wr: &mut Writer, t: &[u8]| {
        wr.u32(1);
        wr.u32(1);
        wr.guid(&[0; 16]);
        wr.u32(0);
        wr.u32(5);
        wr.bytes(b"fuzz\0");
        wr.align(4);
        blob(wr, t);
    };
    for t in [&np, &lrpc] {
        let mut wr = Writer::new();
        entries(&mut wr, t);
        wr.u32(1);
        rec(&mut s, 2, 0, 0, 0xff, &wr.buf);
        let mut wr = Writer::new();
        wr.ptr(false);
        wr.ptr(true);
        blob(&mut wr, t);
        wr.ctx(&Ctx::NULL);
        wr.u32(4);
        rec(&mut s, 2, 3, 0, 0xff, &wr.buf);
        let mut wr = Writer::new();
        entries(&mut wr, t);
        rec(&mut s, 2, 1, 0, 0xff, &wr.buf);
        rec(&mut s, 4, 0, 0, 0xff, t);
    }
    out.push(s);
    // plugplay: register, send, get, unregister, run down
    let mut s = Vec::new();
    rec(&mut s, 3, 0, 0, 0xff, &[]);
    let mut wr = Writer::new();
    wr.wstr(&vmmate_svchost::ndr::w("\\\\?\\HID#VID_1234"));
    wr.u32(0x8000);
    wr.conformant_bytes(&[1, 2, 3, 4]);
    wr.u32(4);
    rec(&mut s, 3, 3, 1, 0xff, &wr.buf);
    rec(&mut s, 3, 1, 0, 0, &[]);
    rec(&mut s, 3, 2, 0, 0, &[]);
    rec(&mut s, 4, 1, 1, 0xff, &[]);
    out.push(s);
    out
}
