//! Connection-oriented DCE/RPC (the protocol Wine's rpcrt4 speaks over `ncacn_np` and
//! `ncalrpc`, both named pipes in Wine): bind / alter-context negotiation, request
//! reassembly, response fragmentation and faults. Pure: bytes in, bytes out; the caller
//! owns the pipe and the interfaces (`Server`).
//!
//! Only what Wine's client sends is accepted: little-endian NDR 2.0, no authentication
//! (a bind with an auth verifier is refused, never silently downgraded).

use crate::ndr::BadStub;

pub const PKT_REQUEST: u8 = 0;
pub const PKT_RESPONSE: u8 = 2;
pub const PKT_FAULT: u8 = 3;
pub const PKT_BIND: u8 = 11;
pub const PKT_BIND_ACK: u8 = 12;
pub const PKT_BIND_NAK: u8 = 13;
pub const PKT_ALTER_CONTEXT: u8 = 14;
pub const PKT_ALTER_CONTEXT_RESP: u8 = 15;

/// Context-handle nonces for the SCM, rpcss and plugplay servers from one process nonce:
/// distinct, so no two servers ever hand a client the same context-handle UUID (a client's
/// rpcrt4 keys its context handles by UUID alone and would send one server's calls to the
/// other's pipe).
pub fn context_nonces(nonce: u64) -> (u64, u64, u64) {
    (nonce, nonce ^ (1 << 32), nonce ^ (2 << 32))
}

pub const FLG_FIRST: u8 = 1;
pub const FLG_LAST: u8 = 2;
pub const FLG_OBJECT_UUID: u8 = 0x80;

/// NDR 2.0 transfer syntax.
pub const NDR20: [u8; 16] = [
    0x04, 0x5d, 0x88, 0x8a, 0xeb, 0x1c, 0xc9, 0x11, 0x9f, 0xe8, 0x08, 0x00, 0x2b, 0x10, 0x48, 0x60,
];

/// Fault status codes (NCA, as Wine's client maps them).
pub const NCA_S_OP_RNG_ERROR: u32 = 0x1c01_0002; // -> RPC_S_PROCNUM_OUT_OF_RANGE
pub const NCA_S_UNK_IF: u32 = 0x1c01_0003; // -> RPC_S_UNKNOWN_IF
pub const NCA_S_PROTO_ERROR: u32 = 0x1c01_000b; // -> RPC_S_PROTOCOL_ERROR
pub const RPC_X_BAD_STUB_DATA: u32 = 1783;

/// Largest fragment we send or expect (Wine's RPC_MAX_PACKET_SIZE).
pub const MAX_FRAG: u16 = 0x16d0;
/// Largest reassembled request we accept: the interfaces here take small arguments.
pub const MAX_REQUEST: usize = 1 << 20;

const HDR: usize = 16;

/// An interface identifier: UUID (wire byte order) and major.minor version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IfaceId {
    pub uuid: [u8; 16],
    pub major: u16,
    pub minor: u16,
}

/// Parse a textual UUID into wire byte order (first three fields little-endian).
pub const fn uuid(s: &str) -> [u8; 16] {
    let b = s.as_bytes();
    let mut raw = [0u8; 16];
    let mut i = 0;
    let mut n = 0;
    while i < b.len() {
        if b[i] != b'-' {
            let hi = hex(b[i]);
            let lo = hex(b[i + 1]);
            raw[n] = hi << 4 | lo;
            n += 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    [
        raw[3], raw[2], raw[1], raw[0], raw[5], raw[4], raw[7], raw[6], raw[8], raw[9], raw[10],
        raw[11], raw[12], raw[13], raw[14], raw[15],
    ]
}

const fn hex(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => panic!("bad uuid"),
    }
}

/// Outcome of one call.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// NDR-encoded out-parameters and return value.
    Ok(Vec<u8>),
    /// A fault PDU with this status.
    Fault(u32),
}

impl From<BadStub> for Reply {
    fn from(_: BadStub) -> Self {
        Reply::Fault(RPC_X_BAD_STUB_DATA)
    }
}

/// What the connection knows about its peer when a call is dispatched.
#[derive(Debug, Clone, Copy)]
pub struct CallInfo {
    /// Association group: context handles are only valid within it.
    pub assoc: u32,
    pub opnum: u16,
}

/// The interfaces served on one endpoint.
pub trait Server {
    /// Index of a supported interface (major version must match, minor may be lower).
    fn find(&self, id: &IfaceId) -> Option<usize>;
    /// Run `opnum` of interface `iface` on NDR stub data. `alive` tells a call that blocks
    /// (plugplay's get_event) whether the client is still connected.
    fn call(&self, iface: usize, info: CallInfo, stub: &[u8], alive: &dyn Fn() -> bool) -> Reply;
    /// A new association group id (never 0).
    fn new_assoc(&self) -> u32;
    /// The endpoint name sent as the bind-ack secondary address.
    fn endpoint(&self) -> &str;
}

struct Pending {
    call_id: u32,
    ctx_id: u16,
    opnum: u16,
    stub: Vec<u8>,
}

/// One client connection (a pipe instance).
pub struct Conn {
    /// Presentation contexts negotiated: (context id, interface index).
    contexts: Vec<(u16, usize)>,
    pub assoc: u32,
    max_send: usize,
    pending: Option<Pending>,
}

impl Default for Conn {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy)]
struct Hdr {
    ptype: u8,
    flags: u8,
    drep: [u8; 4],
    frag_len: usize,
    auth_len: usize,
    call_id: u32,
}

fn header(p: &[u8]) -> Option<Hdr> {
    if p.len() < HDR || p[0] != 5 || p[1] != 0 {
        return None;
    }
    let frag_len = u16::from_le_bytes([p[8], p[9]]) as usize;
    if frag_len != p.len() {
        return None;
    }
    Some(Hdr {
        ptype: p[2],
        flags: p[3],
        drep: [p[4], p[5], p[6], p[7]],
        frag_len,
        auth_len: u16::from_le_bytes([p[10], p[11]]) as usize,
        call_id: u32::from_le_bytes([p[12], p[13], p[14], p[15]]),
    })
}

fn put_header(out: &mut Vec<u8>, ptype: u8, flags: u8, call_id: u32) {
    out.extend_from_slice(&[5, 0, ptype, flags, 0x10, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&call_id.to_le_bytes());
}

fn finish(mut out: Vec<u8>) -> Vec<u8> {
    let n = out.len() as u16;
    out[8..10].copy_from_slice(&n.to_le_bytes());
    out
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// A fault PDU.
pub fn fault(call_id: u32, ctx_id: u16, status: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    put_header(&mut out, PKT_FAULT, FLG_FIRST | FLG_LAST, call_id);
    out.extend_from_slice(&0u32.to_le_bytes()); // alloc hint
    out.extend_from_slice(&ctx_id.to_le_bytes());
    out.extend_from_slice(&[0, 0]); // cancel count, reserved
    out.extend_from_slice(&status.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    finish(out)
}

impl Conn {
    pub fn new() -> Self {
        Self {
            contexts: Vec::new(),
            assoc: 0,
            max_send: MAX_FRAG as usize,
            pending: None,
        }
    }

    /// Handle one received PDU; returns the PDUs to send back (possibly none). `Err` means
    /// the connection must be closed (protocol violation).
    pub fn on_pdu(
        &mut self,
        pdu: &[u8],
        srv: &dyn Server,
        alive: &dyn Fn() -> bool,
    ) -> Result<Vec<Vec<u8>>, ()> {
        let h = header(pdu).ok_or(())?;
        match h.ptype {
            PKT_BIND | PKT_ALTER_CONTEXT => Ok(vec![self.bind(&h, pdu, srv)]),
            PKT_REQUEST => self.request(&h, pdu, srv, alive),
            // auth3, cancel, orphaned, shutdown: nothing to answer.
            16..=19 => Ok(vec![]),
            _ => Err(()),
        }
    }

    fn bind(&mut self, h: &Hdr, p: &[u8], srv: &dyn Server) -> Vec<u8> {
        let alter = h.ptype == PKT_ALTER_CONTEXT;
        let nak = |reason: u16| {
            let mut out = Vec::with_capacity(24);
            put_header(&mut out, PKT_BIND_NAK, FLG_FIRST | FLG_LAST, h.call_id);
            out.extend_from_slice(&reason.to_le_bytes());
            out.extend_from_slice(&[1, 5, 0]); // one protocol version: 5.0
            finish(out)
        };
        // reason 0: not specified; 4: protocol version / data representation not supported
        if h.drep[0] & 0xf0 != 0x10 || h.drep[1] != 0 {
            return nak(4);
        }
        if h.auth_len != 0 {
            crate::log::gap("rpc", "bind with authentication (not supported)");
            return nak(0);
        }
        let (Some(_max_xmit), Some(max_recv), Some(gid)) = (le16(p, 16), le16(p, 18), le32(p, 20))
        else {
            return nak(0);
        };
        let n_ctx = p.get(24).copied().unwrap_or(0) as usize;
        if !alter {
            self.max_send = (max_recv as usize).clamp(1024, MAX_FRAG as usize);
            self.assoc = if gid != 0 { gid } else { srv.new_assoc() };
        }
        let mut results: Vec<(u16, u16, [u8; 20])> = Vec::with_capacity(n_ctx);
        let mut at = 28;
        for _ in 0..n_ctx {
            let (Some(ctx_id), Some(&n_ts)) = (le16(p, at), p.get(at + 2)) else {
                return nak(0);
            };
            let Some(abs) = p.get(at + 4..at + 24) else {
                return nak(0);
            };
            let id = IfaceId {
                uuid: abs[..16].try_into().unwrap(),
                major: u16::from_le_bytes([abs[16], abs[17]]),
                minor: u16::from_le_bytes([abs[18], abs[19]]),
            };
            let ts_start = at + 24;
            at = ts_start + 20 * n_ts as usize;
            let Some(ts) = p.get(ts_start..at) else {
                return nak(0);
            };
            let ndr = ts
                .as_chunks::<20>()
                .0
                .iter()
                .find(|t| t[..16] == NDR20 && le32(&t[..], 16) == Some(2));
            let mut syntax = [0u8; 20];
            let (result, reason) = match (srv.find(&id), ndr) {
                (Some(i), Some(t)) => {
                    syntax.copy_from_slice(t);
                    self.contexts.retain(|&(c, _)| c != ctx_id);
                    self.contexts.push((ctx_id, i));
                    (0, 0) // acceptance
                }
                (None, _) => (2, 1), // provider rejection: abstract syntax not supported
                (Some(_), None) => (2, 2), // provider rejection: transfer syntaxes not supported
            };
            if result != 0 {
                crate::trace!(
                    "bind",
                    "{}: interface {:02x?} v{}.{} rejected (reason {reason})",
                    srv.endpoint(),
                    &id.uuid[..4],
                    id.major,
                    id.minor
                );
            }
            results.push((result, reason, syntax));
        }
        let mut out = Vec::with_capacity(64 + 24 * results.len());
        put_header(
            &mut out,
            if alter {
                PKT_ALTER_CONTEXT_RESP
            } else {
                PKT_BIND_ACK
            },
            FLG_FIRST | FLG_LAST,
            h.call_id,
        );
        out.extend_from_slice(&MAX_FRAG.to_le_bytes());
        out.extend_from_slice(&MAX_FRAG.to_le_bytes());
        out.extend_from_slice(&self.assoc.to_le_bytes());
        // Secondary address: the endpoint (alter-context responses carry an empty one).
        let ep = if alter { "" } else { srv.endpoint() };
        let len = if ep.is_empty() { 0 } else { ep.len() + 1 };
        out.extend_from_slice(&(len as u16).to_le_bytes());
        out.extend_from_slice(ep.as_bytes());
        if len != 0 {
            out.push(0);
        }
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend_from_slice(&[results.len() as u8, 0, 0, 0]);
        for (result, reason, syntax) in results {
            out.extend_from_slice(&result.to_le_bytes());
            out.extend_from_slice(&reason.to_le_bytes());
            out.extend_from_slice(&syntax);
        }
        finish(out)
    }

    fn request(
        &mut self,
        h: &Hdr,
        p: &[u8],
        srv: &dyn Server,
        alive: &dyn Fn() -> bool,
    ) -> Result<Vec<Vec<u8>>, ()> {
        let (Some(_hint), Some(ctx_id), Some(opnum)) = (le32(p, 16), le16(p, 20), le16(p, 22))
        else {
            return Err(());
        };
        let mut body = 24;
        if h.flags & FLG_OBJECT_UUID != 0 {
            body += 16;
        }
        let end = h
            .frag_len
            .checked_sub(if h.auth_len != 0 { h.auth_len + 8 } else { 0 });
        let Some(stub) = end.and_then(|e| p.get(body..e)) else {
            return Err(());
        };
        if h.drep[0] & 0xf0 != 0x10 {
            return Ok(vec![fault(h.call_id, ctx_id, NCA_S_PROTO_ERROR)]);
        }
        if h.flags & FLG_FIRST != 0 {
            self.pending = Some(Pending {
                call_id: h.call_id,
                ctx_id,
                opnum,
                stub: Vec::with_capacity(stub.len()),
            });
        }
        let Some(pend) = self.pending.as_mut() else {
            return Err(()); // a middle fragment without a first one
        };
        if pend.call_id != h.call_id || pend.stub.len() + stub.len() > MAX_REQUEST {
            self.pending = None;
            return Err(());
        }
        pend.stub.extend_from_slice(stub);
        if h.flags & FLG_LAST == 0 {
            return Ok(vec![]);
        }
        let pend = self.pending.take().unwrap();
        let Some(&(_, iface)) = self.contexts.iter().find(|&&(c, _)| c == pend.ctx_id) else {
            return Ok(vec![fault(pend.call_id, pend.ctx_id, NCA_S_UNK_IF)]);
        };
        let info = CallInfo {
            assoc: self.assoc,
            opnum: pend.opnum,
        };
        Ok(match srv.call(iface, info, &pend.stub, alive) {
            Reply::Ok(stub) => self.response(pend.call_id, pend.ctx_id, &stub),
            Reply::Fault(st) => vec![fault(pend.call_id, pend.ctx_id, st)],
        })
    }

    /// Split a response stub into fragments of at most the client's receive size.
    fn response(&self, call_id: u32, ctx_id: u16, stub: &[u8]) -> Vec<Vec<u8>> {
        let room = self.max_send - 24;
        let mut out = Vec::with_capacity(stub.len() / room + 1);
        let mut at = 0;
        loop {
            let n = (stub.len() - at).min(room);
            let mut flags = 0;
            if at == 0 {
                flags |= FLG_FIRST;
            }
            if at + n == stub.len() {
                flags |= FLG_LAST;
            }
            let mut f = Vec::with_capacity(24 + n);
            put_header(&mut f, PKT_RESPONSE, flags, call_id);
            f.extend_from_slice(&((stub.len() - at) as u32).to_le_bytes());
            f.extend_from_slice(&ctx_id.to_le_bytes());
            f.extend_from_slice(&[0, 0]);
            f.extend_from_slice(&stub[at..at + n]);
            out.push(finish(f));
            at += n;
            if at == stub.len() {
                return out;
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::cell::Cell;

    pub const SVCCTL: IfaceId = IfaceId {
        uuid: uuid("367abb81-9844-35f1-ad32-98f038001003"),
        major: 2,
        minor: 0,
    };

    struct Echo {
        assoc: Cell<u32>,
    }
    impl Server for Echo {
        fn find(&self, id: &IfaceId) -> Option<usize> {
            (id.uuid == SVCCTL.uuid && id.major == 2).then_some(0)
        }
        fn call(&self, _: usize, info: CallInfo, stub: &[u8], _: &dyn Fn() -> bool) -> Reply {
            match info.opnum {
                0 => Reply::Ok(stub.to_vec()),
                1 => Reply::Ok(vec![0xab; 10000]),
                _ => Reply::Fault(NCA_S_OP_RNG_ERROR),
            }
        }
        fn new_assoc(&self) -> u32 {
            self.assoc.set(self.assoc.get() + 1);
            self.assoc.get()
        }
        fn endpoint(&self) -> &str {
            "\\pipe\\svcctl"
        }
    }

    /// A bind PDU as Wine's rpcrt4 sends it (RPCRT4_BuildBindHeader).
    pub fn bind_pdu(call_id: u32, gid: u32, iface: &IfaceId, ts: [u8; 16]) -> Vec<u8> {
        let mut p = Vec::new();
        put_header(&mut p, PKT_BIND, FLG_FIRST | FLG_LAST, call_id);
        p.extend_from_slice(&MAX_FRAG.to_le_bytes());
        p.extend_from_slice(&MAX_FRAG.to_le_bytes());
        p.extend_from_slice(&gid.to_le_bytes());
        p.extend_from_slice(&[1, 0, 0, 0]);
        p.extend_from_slice(&0u16.to_le_bytes()); // context id
        p.extend_from_slice(&[1, 0]);
        p.extend_from_slice(&iface.uuid);
        p.extend_from_slice(&iface.major.to_le_bytes());
        p.extend_from_slice(&iface.minor.to_le_bytes());
        p.extend_from_slice(&ts);
        p.extend_from_slice(&2u32.to_le_bytes());
        finish(p)
    }

    pub fn request_pdu(call_id: u32, opnum: u16, flags: u8, stub: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        put_header(&mut p, PKT_REQUEST, flags, call_id);
        p.extend_from_slice(&(stub.len() as u32).to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        p.extend_from_slice(&opnum.to_le_bytes());
        p.extend_from_slice(stub);
        finish(p)
    }

    /// The stub data of a single-fragment response (asserting its shape).
    pub fn response_stub(r: &[u8]) -> &[u8] {
        assert_eq!(r[2], PKT_RESPONSE, "not a response: {r:?}");
        assert_eq!(r[3], FLG_FIRST | FLG_LAST);
        &r[24..]
    }

    #[test]
    fn uuid_text_to_wire() {
        assert_eq!(
            uuid("8a885d04-1ceb-11c9-9fe8-08002b104860"),
            NDR20,
            "NDR transfer syntax"
        );
    }

    #[test]
    fn context_nonces_differ() {
        for n in [0u64, u64::MAX, 0x766d_6d00_1234_5678] {
            let (a, b, c) = context_nonces(n);
            assert!(a != b && b != c && a != c);
        }
    }

    #[test]
    fn bind_then_request_and_response() {
        let srv = Echo {
            assoc: Cell::new(0x55),
        };
        let mut c = Conn::new();
        let ack = c
            .on_pdu(&bind_pdu(1, 0, &SVCCTL, NDR20), &srv, &|| true)
            .unwrap();
        let a = &ack[0];
        assert_eq!(a[2], PKT_BIND_ACK);
        assert_eq!(le16(a, 8).unwrap() as usize, a.len());
        assert_eq!(le32(a, 12), Some(1)); // call id echoed
        assert_eq!(le32(a, 20), Some(0x56)); // new association group
        // secondary address "\pipe\svcctl\0" (13 bytes) at 24, then pad to 4
        assert_eq!(le16(a, 24), Some(13));
        assert_eq!(&a[26..38], b"\\pipe\\svcctl");
        let res = 24 + 2 + 13;
        let res = res + (4 - res % 4) % 4;
        assert_eq!(a[res], 1); // one result
        assert_eq!(le16(a, res + 4), Some(0)); // accepted
        assert_eq!(&a[res + 8..res + 24], &NDR20);

        let r = c
            .on_pdu(
                &request_pdu(2, 0, FLG_FIRST | FLG_LAST, &[1, 2, 3, 4]),
                &srv,
                &|| true,
            )
            .unwrap();
        assert_eq!(response_stub(&r[0]), &[1, 2, 3, 4]);
        assert_eq!(le32(&r[0], 12), Some(2));

        // unknown opnum -> fault with the server's status
        let r = c
            .on_pdu(&request_pdu(3, 9, FLG_FIRST | FLG_LAST, &[]), &srv, &|| {
                true
            })
            .unwrap();
        assert_eq!(r[0][2], PKT_FAULT);
        assert_eq!(le32(&r[0], 24), Some(NCA_S_OP_RNG_ERROR));
    }

    #[test]
    fn fragments_are_reassembled_and_large_replies_split() {
        let srv = Echo {
            assoc: Cell::new(0),
        };
        let mut c = Conn::new();
        c.on_pdu(&bind_pdu(1, 7, &SVCCTL, NDR20), &srv, &|| true)
            .unwrap();
        assert_eq!(c.assoc, 7, "an existing association group is joined");
        assert!(
            c.on_pdu(&request_pdu(5, 0, FLG_FIRST, &[1, 2]), &srv, &|| true)
                .unwrap()
                .is_empty()
        );
        let r = c
            .on_pdu(&request_pdu(5, 0, FLG_LAST, &[3]), &srv, &|| true)
            .unwrap();
        assert_eq!(response_stub(&r[0]), &[1, 2, 3]);
        // A fragment of another call in the middle is a protocol violation.
        c.on_pdu(&request_pdu(6, 0, FLG_FIRST, &[1]), &srv, &|| true)
            .unwrap();
        assert!(
            c.on_pdu(&request_pdu(7, 0, FLG_LAST, &[1]), &srv, &|| true)
                .is_err()
        );

        let r = c
            .on_pdu(&request_pdu(8, 1, FLG_FIRST | FLG_LAST, &[]), &srv, &|| {
                true
            })
            .unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0][3], FLG_FIRST);
        assert_eq!(r[1][3], FLG_LAST);
        assert_eq!(r[0].len(), MAX_FRAG as usize);
        assert_eq!(le32(&r[0], 16), Some(10000)); // alloc hint = all that follows
        assert_eq!(r[0].len() - 24 + r[1].len() - 24, 10000);
    }

    #[test]
    fn unknown_interfaces_and_bad_pdus() {
        let srv = Echo {
            assoc: Cell::new(0),
        };
        let mut c = Conn::new();
        let other = IfaceId {
            uuid: uuid("57c680ac-7bce-4f39-97fd-ffea566754d5"),
            major: 1,
            minor: 0,
        };
        let ack = &c
            .on_pdu(&bind_pdu(1, 0, &other, NDR20), &srv, &|| true)
            .unwrap()[0];
        let res = 24 + 2 + 13;
        let res = res + (4 - res % 4) % 4;
        assert_eq!(le16(ack, res + 4), Some(2)); // provider rejection
        assert_eq!(le16(ack, res + 6), Some(1)); // abstract syntax not supported
        // A request on a context that was never accepted.
        let r = c
            .on_pdu(&request_pdu(2, 0, FLG_FIRST | FLG_LAST, &[]), &srv, &|| {
                true
            })
            .unwrap();
        assert_eq!(le32(&r[0], 24), Some(NCA_S_UNK_IF));
        // Wrong transfer syntax.
        let ack = &c
            .on_pdu(&bind_pdu(1, 0, &SVCCTL, [9; 16]), &srv, &|| true)
            .unwrap()[0];
        assert_eq!(le16(ack, res + 6), Some(2));
        // Truncated, wrong version, length mismatch.
        assert!(c.on_pdu(&[5, 0, 0], &srv, &|| true).is_err());
        let mut p = request_pdu(1, 0, 3, &[]);
        p[0] = 4;
        assert!(c.on_pdu(&p, &srv, &|| true).is_err());
        let mut p = request_pdu(1, 0, 3, &[1, 2]);
        p.pop();
        assert!(c.on_pdu(&p, &srv, &|| true).is_err());
        // Big-endian data representation is refused at bind.
        let mut p = bind_pdu(1, 0, &SVCCTL, NDR20);
        p[4] = 0;
        assert_eq!(c.on_pdu(&p, &srv, &|| true).unwrap()[0][2], PKT_BIND_NAK);
    }
}
