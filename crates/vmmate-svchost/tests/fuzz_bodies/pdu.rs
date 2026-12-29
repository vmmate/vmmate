// The pdu fuzz body: connection-oriented DCE/RPC framing as one pipe instance sees it. The
// input is a stream of PDUs cut at each header's frag_length (as a message-mode pipe hands
// them over), each fed to pdu::Conn::on_pdu against a two-interface server whose calls echo,
// grow or fault. A rejected PDU closes the connection and the next one starts a new
// instance, as win.rs does. Checked: every PDU sent back is well formed (version 5.0,
// frag_length equal to its length, at most MAX_FRAG), a dispatched stub is no longer than
// the request fragments received since its first fragment (and MAX_REQUEST), and the
// response fragments carry exactly the server's reply with correct first/last flags and
// alloc hints. Returns how many calls reached the server.

use std::cell::{Cell, RefCell};
use vmmate_svchost::ndr::Writer;
use vmmate_svchost::pdu::{
    self, CallInfo, Conn, FLG_FIRST, FLG_LAST, IfaceId, MAX_FRAG, MAX_REQUEST, NDR20, Reply, Server,
};

const IFACES: [IfaceId; 2] = [vmmate_svchost::svcctl::IFACE, vmmate_svchost::rpcss::EPM];

struct Fake {
    assoc: Cell<u32>,
    calls: Cell<usize>,
    last_stub: Cell<usize>,
    reply: RefCell<Option<Reply>>,
}

impl Server for Fake {
    fn find(&self, id: &IfaceId) -> Option<usize> {
        IFACES
            .iter()
            .position(|i| i.uuid == id.uuid && i.major == id.major && id.minor <= i.minor)
    }
    fn call(&self, _iface: usize, info: CallInfo, stub: &[u8], _alive: &dyn Fn() -> bool) -> Reply {
        self.calls.set(self.calls.get() + 1);
        self.last_stub.set(stub.len());
        let r = match info.opnum % 4 {
            0 => Reply::Ok(stub.to_vec()),
            // a reply that needs several fragments
            1 => Reply::Ok(vec![0xab; le32(stub, 0).unwrap_or(0) as usize % 70_000]),
            2 => Reply::Fault(stub.len() as u32),
            _ => Reply::Ok(Vec::new()),
        };
        let out = match &r {
            Reply::Ok(v) => Reply::Ok(v.clone()),
            Reply::Fault(s) => Reply::Fault(*s),
        };
        *self.reply.borrow_mut() = Some(out);
        r
    }
    fn new_assoc(&self) -> u32 {
        self.assoc.set(self.assoc.get().wrapping_add(1).max(1));
        self.assoc.get()
    }
    fn endpoint(&self) -> &str {
        "\\pipe\\svcctl"
    }
}

fn u16_at(b: &[u8], at: usize) -> usize {
    u16::from_le_bytes([b[at], b[at + 1]]) as usize
}

/// A bind-ack / alter-context response: header, sizes, secondary address, padding, then
/// one 24-byte result per context, exactly filling the PDU.
fn check_bind_reply(out: &[u8]) {
    assert!(out.len() >= 26, "short bind reply");
    let sec = u16_at(out, 24);
    let res = (26 + sec).next_multiple_of(4);
    assert!(out.len() >= res + 4, "bind reply without results");
    let n = out[res] as usize;
    assert_eq!(out.len(), res + 4 + 24 * n, "bind reply length");
}

pub fn run(data: &[u8]) -> usize {
    let srv = Fake {
        assoc: Cell::new(0),
        calls: Cell::new(0),
        last_stub: Cell::new(0),
        reply: RefCell::new(None),
    };
    let mut conn = Conn::new();
    // request bytes received since the last first fragment (bounds the reassembled stub)
    let mut since_first = 0usize;
    let mut at = 0;
    while at < data.len() {
        let rest = &data[at..];
        let n = if rest.len() >= 10 {
            u16_at(rest, 8)
        } else {
            rest.len()
        };
        let n = n.clamp(1, rest.len());
        let frame = &rest[..n];
        at += n;
        if frame.len() >= 16 && frame[2] == pdu::PKT_REQUEST {
            if frame[3] & FLG_FIRST != 0 {
                since_first = 0;
            }
            since_first += frame.len();
        }
        let calls = srv.calls.get();
        *srv.reply.borrow_mut() = None;
        let Ok(outs) = conn.on_pdu(frame, &srv, &|| false) else {
            conn = Conn::new();
            continue;
        };
        if srv.calls.get() != calls {
            let len = srv.last_stub.get();
            assert!(
                len <= since_first,
                "stub {len} > {since_first} bytes received"
            );
            assert!(len <= MAX_REQUEST);
        }
        for o in &outs {
            assert!(
                o.len() >= 16 && o[0] == 5 && o[1] == 0,
                "bad header {o:02x?}"
            );
            assert_eq!(u16_at(o, 8), o.len(), "frag_length");
            assert!(o.len() <= MAX_FRAG as usize, "fragment over MAX_FRAG");
            assert_eq!(&o[12..16], &frame[12..16], "call id echoed");
            match o[2] {
                pdu::PKT_BIND_ACK | pdu::PKT_ALTER_CONTEXT_RESP => check_bind_reply(o),
                pdu::PKT_BIND_NAK => assert_eq!(o.len(), 21),
                pdu::PKT_FAULT => assert_eq!(o.len(), 32),
                pdu::PKT_RESPONSE => {}
                t => panic!("unexpected PDU type {t}"),
            }
        }
        let responses: Vec<&Vec<u8>> = outs.iter().filter(|o| o[2] == pdu::PKT_RESPONSE).collect();
        if let Some(Reply::Ok(reply)) = srv.reply.borrow().as_ref() {
            assert_eq!(responses.len(), outs.len(), "a reply is only responses");
            let mut got = Vec::new();
            for (i, r) in responses.iter().enumerate() {
                let first = r[3] & FLG_FIRST != 0;
                let last = r[3] & FLG_LAST != 0;
                assert_eq!(first, i == 0, "first flag");
                assert_eq!(last, i + 1 == responses.len(), "last flag");
                assert_eq!(
                    le32(r, 16),
                    Some((reply.len() - got.len()) as u32),
                    "alloc hint"
                );
                got.extend_from_slice(&r[24..]);
            }
            assert_eq!(&got, reply, "response stub");
        } else {
            assert!(responses.is_empty(), "responses without a reply");
        }
    }
    srv.calls.get()
}

/// A PDU header as Wine's rpcrt4 writes it (little-endian, NDR).
#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
fn frame(ptype: u8, flags: u8, call_id: u32, body: &[u8]) -> Vec<u8> {
    let mut p = vec![5, 0, ptype, flags, 0x10, 0, 0, 0];
    p.extend_from_slice(&((16 + body.len()) as u16).to_le_bytes());
    p.extend_from_slice(&[0, 0]);
    p.extend_from_slice(&call_id.to_le_bytes());
    p.extend_from_slice(body);
    p
}

#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
fn bind(ptype: u8, call_id: u32, ifaces: &[IfaceId]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&MAX_FRAG.to_le_bytes());
    b.extend_from_slice(&MAX_FRAG.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&[ifaces.len() as u8, 0, 0, 0]);
    for (i, id) in ifaces.iter().enumerate() {
        b.extend_from_slice(&(i as u16).to_le_bytes());
        b.extend_from_slice(&[1, 0]);
        b.extend_from_slice(&id.uuid);
        b.extend_from_slice(&id.major.to_le_bytes());
        b.extend_from_slice(&id.minor.to_le_bytes());
        b.extend_from_slice(&NDR20);
        b.extend_from_slice(&2u32.to_le_bytes());
    }
    frame(ptype, FLG_FIRST | FLG_LAST, call_id, &b)
}

#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
fn request(call_id: u32, ctx: u16, opnum: u16, flags: u8, stub: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&(stub.len() as u32).to_le_bytes());
    b.extend_from_slice(&ctx.to_le_bytes());
    b.extend_from_slice(&opnum.to_le_bytes());
    b.extend_from_slice(stub);
    frame(pdu::PKT_REQUEST, flags, call_id, &b)
}

/// Seeds: a bind of both interfaces followed by single-fragment calls, a fragmented call,
/// a large fragmented reply, an alter-context and a fault.
#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
pub fn seeds() -> Vec<Vec<u8>> {
    let mut stub = Writer::new();
    stub.u32(9000);
    stub.wstr(&vmmate_svchost::ndr::w("Spooler"));
    let both = FLG_FIRST | FLG_LAST;
    let mut out = Vec::new();
    let mut s = bind(pdu::PKT_BIND, 1, &IFACES);
    s.extend(request(2, 0, 0, both, &stub.buf));
    s.extend(request(3, 1, 1, both, &stub.buf));
    out.push(s);
    let mut s = bind(pdu::PKT_BIND, 1, &IFACES[..1]);
    s.extend(request(2, 0, 0, FLG_FIRST, &stub.buf[..8]));
    s.extend(request(2, 0, 0, 0, &stub.buf[8..12]));
    s.extend(request(2, 0, 0, FLG_LAST, &stub.buf[12..]));
    s.extend(bind(pdu::PKT_ALTER_CONTEXT, 4, &IFACES[1..]));
    s.extend(request(5, 0, 2, both, &[1, 2, 3]));
    out.push(s);
    let mut s = bind(pdu::PKT_BIND, 7, &IFACES[1..]);
    s.extend(request(8, 0, 5, both, &69_000u32.to_le_bytes()));
    s.extend(request(9, 0, 3, both | pdu::FLG_OBJECT_UUID, &[0; 20]));
    out.push(s);
    out
}
