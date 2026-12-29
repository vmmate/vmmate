// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - programs/rpcss/rpcss_main.c
//   Copyright 2001, Ove Kåven, TransGaming Technologies Inc.
//   Copyright 2002 Greg Turner
// - programs/rpcss/irotp.c
//   Copyright 2007 Robert Shearman
// - programs/rpcss/epmp.c
//   Copyright (C) 2007 Robert Shearman for CodeWeavers
// - include/wine/irpcss.idl
//   Copyright 2019 Nikolay Sivov for CodeWeavers
// - include/wine/irot.idl
//   Copyright 2007 Robert Shearman for CodeWeavers
// - include/wine/epm.idl
//   Copyright 2006 Robert Shearman (for CodeWeavers)
//! What Wine's rpcss.exe serves, in this process: COM's local-server class registry and
//! thread sequence ids (`irpcss` on ncalrpc `irpcss`), the running object table (`irot` on
//! ncalrpc `irot`) and the RPC endpoint mapper (`epm` on `\pipe\epmapper` and ncalrpc
//! `epmapper`). Wire formats follow Wine's IDL (`include/wine/irpcss.idl`, `irot.idl`,
//! `epm.idl`) as Wine's NDR engine marshals them; the semantics are rpcss's.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::ndr::{BadStub, Ctx, Reader, Result as NdrResult, Writer};
use crate::pdu::{IfaceId, NCA_S_OP_RNG_ERROR, Reply, uuid};

pub const IRPCSS: IfaceId = IfaceId {
    uuid: uuid("85da4974-edc7-40ff-bad4-9c4525a8d044"),
    major: 0,
    minor: 0,
};
pub const IROT: IfaceId = IfaceId {
    uuid: uuid("7a98c254-6808-11cf-b73b-00aa00b677a8"),
    major: 0,
    minor: 2,
};
pub const EPM: IfaceId = IfaceId {
    uuid: uuid("e1af8308-5d1f-11c9-91a4-08002b14a0fa"),
    major: 3,
    minor: 0,
};

const S_OK: u32 = 0;
const S_FALSE: u32 = 1;
const E_INVALIDARG: u32 = 0x8007_0057;
const E_NOINTERFACE: u32 = 0x8000_4002;
const MK_S_MONIKERALREADYREGISTERED: u32 = 0x0004_01e7;
const MK_E_UNAVAILABLE: u32 = 0x8004_01e3;
const EPT_S_NOT_REGISTERED: u32 = 1753;
const EPT_S_CANT_PERFORM_OP: u32 = 1752;
const RPC_S_INVALID_ARG: u32 = 87;

/// Largest marshalled interface / moniker / tower kept (COM OBJREFs are a few hundred bytes).
const MAX_BLOB: usize = 64 << 10;
/// What guest calls can make this process keep (Wine's rpcss has no limit): running-object
/// entries per client association and in all, registered class objects and endpoint-map
/// entries in all, and at most MAX_TABLE_BYTES of marshalled data per table. A client names
/// its own association group, so only the totals bound memory; a table that is full stays
/// full until its entries are revoked (classes and endpoints have no rundown), which costs a
/// failed registration where the unbounded tables cost the whole process (panic=abort on
/// OOM). A call past a limit fails as Windows fails it when out of memory or space.
const MAX_ROT_PER_CLIENT: usize = 4096;
const MAX_ROT: usize = 16384;
const MAX_CLASSES: usize = 4096;
const MAX_EPT: usize = 4096;
const MAX_TABLE_BYTES: usize = 64 << 20;
const E_OUTOFMEMORY: u32 = 0x8007_000e;

struct Class {
    clsid: [u8; 16],
    cookie: u32,
    object: Vec<u8>,
    single_use: bool,
}

struct RotEntry {
    cookie: u32,
    assoc: u32,
    moniker_data: Vec<u8>,
    object: Vec<u8>,
    moniker: Vec<u8>,
    time: (u32, u32),
}

struct EptEntry {
    object: [u8; 16],
    tower: Vec<u8>,
    key: TowerKey,
}

/// What an endpoint-map lookup compares: interface, transfer syntax, protocol stack.
#[derive(Debug, Clone, PartialEq)]
pub struct TowerKey {
    pub iface: [u8; 16],
    pub major: u16,
    pub minor: u16,
    pub syntax: [u8; 20],
    pub protocols: Vec<u8>,
}

#[derive(Default)]
pub struct Rpcss {
    classes: Mutex<Vec<Class>>,
    rot: Mutex<Vec<RotEntry>>,
    ept: Mutex<Vec<EptEntry>>,
    next_cookie: AtomicU32,
    next_rot: AtomicU32,
    thread_seq: AtomicU32,
    nonce: u64,
}

/// `[unique]` pointer to a conformant struct `{ ULONG n; [size_is(n)] BYTE data[]; }`
/// (MInterfacePointer, InterfaceData, MonikerComparisonData): max count, n, bytes.
fn blob(r: &mut Reader) -> NdrResult<Vec<u8>> {
    let max = r.u32()? as usize;
    let n = r.u32()? as usize;
    if n != max || n > MAX_BLOB {
        return Err(BadStub);
    }
    Ok(r.bytes(n)?.to_vec())
}

fn put_blob(wr: &mut Writer, b: &[u8]) {
    wr.u32(b.len() as u32);
    wr.u32(b.len() as u32);
    wr.bytes(b);
}

fn put_opt_blob(wr: &mut Writer, b: Option<&[u8]>) {
    wr.ptr(b.is_some());
    if let Some(b) = b {
        put_blob(wr, b);
    }
}

/// Parse a protocol tower (floor count, then lhs/rhs octet strings per floor).
pub fn tower_key(t: &[u8]) -> Option<TowerKey> {
    let mut r = Reader::new(t);
    let floors = u16::from_le_bytes(r.bytes(2).ok()?.try_into().ok()?);
    if floors < 3 {
        return None;
    }
    let mut lhs_rhs = Vec::with_capacity(floors as usize);
    for _ in 0..floors {
        // rpcrt4 always writes a floor count of 5, but an ncalrpc tower has only three
        // floors (interface, syntax, pipe name): the data ends first.
        if r.remaining() == 0 && lhs_rhs.len() >= 3 {
            break;
        }
        let l = u16::from_le_bytes(r.bytes(2).ok()?.try_into().ok()?) as usize;
        let lhs = r.bytes(l).ok()?;
        let l = u16::from_le_bytes(r.bytes(2).ok()?.try_into().ok()?) as usize;
        let rhs = r.bytes(l).ok()?;
        lhs_rhs.push((lhs, rhs));
    }
    let (l1, r1) = lhs_rhs[0];
    let (l2, r2) = lhs_rhs[1];
    if l1.len() != 19
        || l1[0] != 0x0d
        || r1.len() != 2
        || l2.len() != 19
        || l2[0] != 0x0d
        || r2.len() != 2
    {
        return None;
    }
    let mut syntax = [0u8; 20];
    syntax[..16].copy_from_slice(&l2[1..17]);
    syntax[16..18].copy_from_slice(&l2[17..19]);
    syntax[18..20].copy_from_slice(r2);
    Some(TowerKey {
        iface: l1[1..17].try_into().unwrap(),
        major: u16::from_le_bytes([l1[17], l1[18]]),
        minor: u16::from_le_bytes([r1[0], r1[1]]),
        syntax,
        protocols: lhs_rhs[2..]
            .iter()
            .map(|(l, _)| l.first().copied())
            .collect::<Option<Vec<u8>>>()?,
    })
}

impl Rpcss {
    pub fn new(nonce: u64) -> Self {
        Self {
            nonce,
            next_rot: AtomicU32::new(1),
            ..Default::default()
        }
    }

    pub fn call(&self, iface: &IfaceId, assoc: u32, op: u16, stub: &[u8]) -> Reply {
        let mut r = Reader::new(stub);
        let mut wr = Writer::new();
        let (name, res) = if *iface == IRPCSS {
            ("irpcss", self.irpcss(op, &mut r, &mut wr))
        } else if *iface == IROT {
            ("irot", self.irot(assoc, op, &mut r, &mut wr))
        } else {
            ("epm", self.epm(op, &mut r, &mut wr))
        };
        crate::trace!("rpcss", "{name} opnum {op} ({} bytes)", stub.len());
        match res {
            Ok(true) => Reply::Ok(wr.buf),
            Ok(false) => {
                crate::log::gap(name, &format!("opnum{op}"));
                Reply::Fault(NCA_S_OP_RNG_ERROR)
            }
            Err(e) => {
                crate::err!("rpcss", "{name} opnum {op}: malformed request");
                e.into()
            }
        }
    }

    fn irpcss(&self, op: u16, r: &mut Reader, wr: &mut Writer) -> NdrResult<bool> {
        match op {
            // irpcss_server_register(clsid, flags, [unique] MInterfacePointer, [out] cookie)
            0 => {
                let clsid = r.guid()?;
                let flags = r.u32()?;
                let object = if r.ptr()? {
                    blob(r)?
                } else {
                    return Err(BadStub);
                };
                let mut classes = self.classes.lock().unwrap();
                let bytes: usize = classes.iter().map(|c| c.object.len()).sum();
                if classes.len() >= MAX_CLASSES || bytes + object.len() > MAX_TABLE_BYTES {
                    wr.u32(0);
                    wr.u32(E_OUTOFMEMORY);
                    return Ok(true);
                }
                let cookie = self.next_cookie.fetch_add(1, Ordering::Relaxed) + 1;
                classes.push(Class {
                    clsid,
                    cookie,
                    object,
                    // REGCLS_MULTIPLEUSE | REGCLS_MULTI_SEPARATE
                    single_use: flags & 0x5 == 0,
                });
                wr.u32(cookie);
                wr.u32(S_OK);
            }
            // irpcss_server_revoke(cookie)
            1 => {
                let cookie = r.u32()?;
                self.classes.lock().unwrap().retain(|c| c.cookie != cookie);
                wr.u32(S_OK);
            }
            // irpcss_get_class_object(clsid, [out] PMInterfacePointer *)
            2 => {
                let clsid = r.guid()?;
                let mut classes = self.classes.lock().unwrap();
                let found = classes.iter().position(|c| c.clsid == clsid);
                let object = found.map(|i| {
                    if classes[i].single_use {
                        classes.remove(i).object
                    } else {
                        classes[i].object.clone()
                    }
                });
                put_opt_blob(wr, object.as_deref());
                wr.u32(if object.is_some() {
                    S_OK
                } else {
                    E_NOINTERFACE
                });
            }
            // irpcss_get_thread_seq_id([out] DWORD *)
            3 => {
                wr.u32(self.thread_seq.fetch_add(1, Ordering::Relaxed) + 1);
                wr.u32(S_OK);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn irot(&self, assoc: u32, op: u16, r: &mut Reader, wr: &mut Writer) -> NdrResult<bool> {
        let mut rot = self.rot.lock().unwrap();
        match op {
            // IrotRegister(data, object, moniker, time, flags, [out] cookie, [out] ctx)
            0 => {
                let moniker_data = blob(r)?;
                let object = blob(r)?;
                let moniker = blob(r)?;
                let time = (r.u32()?, r.u32()?);
                let flags = r.u32()?;
                if flags & !0x3 != 0 {
                    wr.u32(0);
                    wr.ctx(&Ctx::NULL);
                    wr.u32(E_INVALIDARG);
                    return Ok(true);
                }
                let bytes: usize = rot
                    .iter()
                    .map(|e| e.moniker_data.len() + e.object.len() + e.moniker.len())
                    .sum();
                let new = moniker_data.len() + object.len() + moniker.len();
                if rot.len() >= MAX_ROT
                    || bytes + new > MAX_TABLE_BYTES
                    || rot.iter().filter(|e| e.assoc == assoc).count() >= MAX_ROT_PER_CLIENT
                {
                    wr.u32(0);
                    wr.ctx(&Ctx::NULL);
                    wr.u32(E_OUTOFMEMORY);
                    return Ok(true);
                }
                let hr = if rot.iter().any(|e| e.moniker_data == moniker_data) {
                    MK_S_MONIKERALREADYREGISTERED
                } else {
                    S_OK
                };
                let cookie = self.next_rot.fetch_add(1, Ordering::Relaxed) + 1;
                let mut ctx = [0u8; 16];
                ctx[..8].copy_from_slice(&self.nonce.to_le_bytes());
                ctx[8..12].copy_from_slice(&cookie.to_le_bytes());
                ctx[12..].copy_from_slice(b"irot");
                rot.push(RotEntry {
                    cookie,
                    assoc,
                    moniker_data,
                    object,
                    moniker,
                    time,
                });
                wr.u32(cookie);
                wr.ctx(&Ctx {
                    attributes: 0,
                    uuid: ctx,
                });
                wr.u32(hr);
            }
            // IrotRevoke(cookie, [in,out] ctx, [out] PInterfaceData obj, [out] mk)
            1 => {
                let cookie = r.u32()?;
                let ctx = r.ctx()?;
                match rot.iter().position(|e| e.cookie == cookie) {
                    Some(i) => {
                        let e = rot.remove(i);
                        wr.ctx(&Ctx::NULL);
                        put_opt_blob(wr, Some(&e.object));
                        put_opt_blob(wr, Some(&e.moniker));
                        wr.u32(S_OK);
                    }
                    None => {
                        wr.ctx(&ctx);
                        put_opt_blob(wr, None);
                        put_opt_blob(wr, None);
                        wr.u32(E_INVALIDARG);
                    }
                }
            }
            // IrotIsRunning(data)
            2 => {
                let data = blob(r)?;
                wr.u32(if rot.iter().any(|e| e.moniker_data == data) {
                    S_OK
                } else {
                    S_FALSE
                });
            }
            // IrotGetObject(data, [out] PInterfaceData obj, [out] cookie)
            3 => {
                let data = blob(r)?;
                match rot.iter().find(|e| e.moniker_data == data) {
                    Some(e) => {
                        put_opt_blob(wr, Some(&e.object));
                        wr.u32(e.cookie);
                        wr.u32(S_OK);
                    }
                    None => {
                        put_opt_blob(wr, None);
                        wr.u32(0);
                        wr.u32(MK_E_UNAVAILABLE);
                    }
                }
            }
            // IrotNoteChangeTime(cookie, time)
            4 => {
                let cookie = r.u32()?;
                let time = (r.u32()?, r.u32()?);
                wr.u32(match rot.iter_mut().find(|e| e.cookie == cookie) {
                    Some(e) => {
                        e.time = time;
                        S_OK
                    }
                    None => E_INVALIDARG,
                });
            }
            // IrotGetTimeOfLastChange(data, [out] FILETIME)
            5 => {
                let data = blob(r)?;
                let (t, hr) = match rot.iter().find(|e| e.moniker_data == data) {
                    Some(e) => (e.time, S_OK),
                    None => ((0, 0), MK_E_UNAVAILABLE),
                };
                wr.u32(t.0);
                wr.u32(t.1);
                wr.u32(hr);
            }
            // IrotEnumRunning([out] PInterfaceList *): monikers of every entry
            6 => {
                wr.ptr(true);
                wr.u32(rot.len() as u32); // conformance
                wr.u32(rot.len() as u32); // size
                for _ in rot.iter() {
                    wr.ptr(true);
                }
                for e in rot.iter() {
                    put_blob(wr, &e.moniker);
                }
                wr.u32(S_OK);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn epm(&self, op: u16, r: &mut Reader, wr: &mut Writer) -> NdrResult<bool> {
        match op {
            // ept_insert(num, [size_is(num)] ept_entry_t[], replace, [out] status)
            // ept_delete(num, [size_is(num)] ept_entry_t[], [out] status)
            0 | 1 => {
                let n = r.u32()?;
                let entries = ept_entries(r, n)?;
                let replace = if op == 0 { r.u32()? != 0 } else { false };
                let mut ept = self.ept.lock().unwrap();
                let mut status = 0;
                for (object, _annotation, tower) in entries {
                    let Some(key) = tower_key(&tower) else {
                        status = RPC_S_INVALID_ARG;
                        break;
                    };
                    let pos = ept.iter().position(|e| e.object == object && e.key == key);
                    if op == 0 {
                        if replace && let Some(i) = pos {
                            ept.remove(i);
                        }
                        let bytes: usize = ept.iter().map(|e| e.tower.len()).sum();
                        if ept.len() >= MAX_EPT || bytes + tower.len() > MAX_TABLE_BYTES {
                            status = EPT_S_CANT_PERFORM_OP;
                            break;
                        }
                        ept.push(EptEntry { object, tower, key });
                    } else if let Some(i) = pos {
                        ept.remove(i);
                    } else {
                        status = EPT_S_NOT_REGISTERED;
                        break;
                    }
                }
                wr.u32(status);
            }
            // ept_map([ptr] object, [ptr] map_tower, [in,out] ctx, max_towers,
            //   [out] num_towers, [out,length_is,size_is] twr_p_t towers[], [out] status)
            3 => {
                let object = if r.ptr()? { Some(r.guid()?) } else { None };
                let map = if r.ptr()? { Some(blob(r)?) } else { None };
                let ctx = r.ctx()?;
                let max = r.u32()?;
                let key = map.as_deref().and_then(tower_key);
                let ept = self.ept.lock().unwrap();
                let found: Vec<&EptEntry> = match &key {
                    Some(k) => ept
                        .iter()
                        .filter(|e| {
                            e.key.iface == k.iface
                                && e.key.major == k.major
                                && e.key.minor >= k.minor
                                && e.key.syntax == k.syntax
                                && e.key.protocols == k.protocols
                                && match object {
                                    None => e.object == [0; 16],
                                    Some(o) => o == e.object,
                                }
                        })
                        .collect(),
                    None => vec![],
                };
                let n = found.len().min(max as usize);
                wr.ctx(&ctx);
                wr.u32(found.len() as u32);
                wr.u32(max);
                wr.u32(0);
                wr.u32(n as u32);
                for _ in 0..n {
                    wr.ptr(true);
                }
                for e in &found[..n] {
                    put_blob(wr, &e.tower);
                }
                wr.u32(if key.is_none() { RPC_S_INVALID_ARG } else { 0 });
            }
            // ept_lookup, ept_lookup_handle_free, ept_inq_object, ept_mgmt_delete: not
            // implemented by Wine either (EPT_S_CANT_PERFORM_OP); reported as a gap.
            2 | 4..=6 => {
                crate::log::gap("epm", &format!("opnum{op}"));
                return Ok(match op {
                    // ept_lookup_handle_free([in,out] ctx, [out] status)
                    4 => {
                        let ctx = r.ctx()?;
                        wr.ctx(&ctx);
                        wr.u32(EPT_S_CANT_PERFORM_OP);
                        true
                    }
                    // ept_inq_object([out] GUID, [out] status)
                    5 => {
                        wr.guid(&[0; 16]);
                        wr.u32(EPT_S_CANT_PERFORM_OP);
                        true
                    }
                    _ => false,
                });
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The client association is gone: its running-object-table entries go too.
    pub fn rundown(&self, assoc: u32) {
        self.rot.lock().unwrap().retain(|e| e.assoc != assoc);
    }

    #[cfg(test)]
    fn rot_len(&self) -> usize {
        self.rot.lock().unwrap().len()
    }
}

/// `[size_is(n)] ept_entry_t entries[]` as Wine's NDR engine marshals the complex struct
/// array: conformance, then per entry the object GUID and the annotation (a fixed-size
/// `[string] char[64]`: offset, count, chars; the embedded `[ref]` tower pointer takes no
/// space in place), then the towers.
/// (object, annotation, tower) of one endpoint-map entry.
type WireEntry = ([u8; 16], Vec<u8>, Vec<u8>);

fn ept_entries(r: &mut Reader, n: u32) -> NdrResult<Vec<WireEntry>> {
    let max = r.u32()?;
    if max != n || n as usize > r.remaining() / 24 {
        return Err(BadStub);
    }
    let mut heads = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let object = r.guid()?;
        let offset = r.u32()?;
        let count = r.u32()? as usize;
        if offset != 0 || count > 64 {
            return Err(BadStub);
        }
        heads.push((object, r.bytes(count)?.to_vec()));
    }
    heads
        .into_iter()
        .map(|(object, annotation)| Ok((object, annotation, blob(r)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(r: Reply) -> Vec<u8> {
        match r {
            Reply::Ok(b) => b,
            Reply::Fault(f) => panic!("fault {f:#x}"),
        }
    }

    #[test]
    fn local_server_classes_and_thread_ids() {
        let s = Rpcss::new(1);
        let clsid = crate::pdu::uuid("9ba05972-f6a8-11cf-a442-00a0c90a8f39");
        let reg = |flags: u32, obj: &[u8]| {
            let mut wr = Writer::new();
            wr.guid(&clsid);
            wr.u32(flags);
            wr.ptr(true);
            put_blob(&mut wr, obj);
            let out = ok(s.call(&IRPCSS, 1, 0, &wr.buf));
            u32::from_le_bytes(out[..4].try_into().unwrap())
        };
        let get = || {
            let mut wr = Writer::new();
            wr.guid(&clsid);
            let out = ok(s.call(&IRPCSS, 1, 2, &wr.buf));
            let mut r = Reader::new(&out);
            let obj = if r.ptr().unwrap() {
                Some(blob(&mut r).unwrap())
            } else {
                None
            };
            (obj, r.u32().unwrap())
        };
        // Multiple-use registration (REGCLS_MULTIPLEUSE) stays.
        let c1 = reg(1, b"OBJREF-1");
        assert_eq!(get(), (Some(b"OBJREF-1".to_vec()), S_OK));
        assert_eq!(get().1, S_OK);
        let mut wr = Writer::new();
        wr.u32(c1);
        assert_eq!(ok(s.call(&IRPCSS, 1, 1, &wr.buf)), S_OK.to_le_bytes());
        assert_eq!(get(), (None, E_NOINTERFACE));
        // Single-use is handed out once.
        reg(0, b"once");
        assert_eq!(get().0.as_deref(), Some(&b"once"[..]));
        assert_eq!(get().1, E_NOINTERFACE);
        // Thread sequence ids count up.
        let a = ok(s.call(&IRPCSS, 1, 3, &[]));
        let b = ok(s.call(&IRPCSS, 1, 3, &[]));
        assert_eq!(&a[4..], &[0, 0, 0, 0]);
        assert_eq!(
            u32::from_le_bytes(b[..4].try_into().unwrap()),
            u32::from_le_bytes(a[..4].try_into().unwrap()) + 1
        );
        // Malformed: pointer present but truncated.
        let mut wr = Writer::new();
        wr.guid(&clsid);
        wr.u32(1);
        wr.ptr(true);
        wr.u32(100);
        assert_eq!(
            s.call(&IRPCSS, 1, 0, &wr.buf),
            Reply::Fault(crate::pdu::RPC_X_BAD_STUB_DATA)
        );
        assert_eq!(s.call(&IRPCSS, 1, 9, &[]), Reply::Fault(NCA_S_OP_RNG_ERROR));
    }

    #[test]
    fn running_object_table() {
        let s = Rpcss::new(1);
        let register = |assoc: u32, data: &[u8]| {
            let mut wr = Writer::new();
            put_blob(&mut wr, data);
            put_blob(&mut wr, b"object");
            put_blob(&mut wr, b"moniker");
            wr.u32(5);
            wr.u32(6);
            wr.u32(1);
            let out = ok(s.call(&IROT, assoc, 0, &wr.buf));
            let mut r = Reader::new(&out);
            (r.u32().unwrap(), r.ctx().unwrap(), r.u32().unwrap())
        };
        let (cookie, ctx, hr) = register(1, b"key");
        assert_eq!(hr, S_OK);
        assert!(!ctx.is_null());
        assert_eq!(register(2, b"key").2, MK_S_MONIKERALREADYREGISTERED);
        // IsRunning / GetObject / GetTimeOfLastChange
        let mut q = Writer::new();
        put_blob(&mut q, b"key");
        assert_eq!(ok(s.call(&IROT, 1, 2, &q.buf)), S_OK.to_le_bytes());
        let out = ok(s.call(&IROT, 1, 3, &q.buf));
        let mut r = Reader::new(&out);
        assert!(r.ptr().unwrap());
        assert_eq!(blob(&mut r).unwrap(), b"object");
        assert_eq!((r.u32(), r.u32()), (Ok(cookie), Ok(S_OK)));
        let out = ok(s.call(&IROT, 1, 5, &q.buf));
        assert_eq!(out, [5, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0]);
        // NoteChangeTime
        let mut wr = Writer::new();
        wr.u32(cookie);
        wr.u32(7);
        wr.u32(8);
        assert_eq!(ok(s.call(&IROT, 1, 4, &wr.buf)), S_OK.to_le_bytes());
        // EnumRunning: both monikers.
        let out = ok(s.call(&IROT, 1, 6, &[]));
        let mut r = Reader::new(&out);
        assert!(r.ptr().unwrap());
        assert_eq!((r.u32(), r.u32()), (Ok(2), Ok(2)));
        assert!(r.ptr().unwrap() && r.ptr().unwrap());
        assert_eq!(blob(&mut r).unwrap(), b"moniker");
        assert_eq!(blob(&mut r).unwrap(), b"moniker");
        assert_eq!(r.u32(), Ok(S_OK));
        // Revoke returns the data and a NULL context; a second revoke fails.
        let mut wr = Writer::new();
        wr.u32(cookie);
        wr.ctx(&ctx);
        let out = ok(s.call(&IROT, 1, 1, &wr.buf));
        let mut r = Reader::new(&out);
        assert!(r.ctx().unwrap().is_null());
        assert!(r.ptr().unwrap());
        assert_eq!(blob(&mut r).unwrap(), b"object");
        let out = ok(s.call(&IROT, 1, 1, &wr.buf));
        assert_eq!(&out[out.len() - 4..], E_INVALIDARG.to_le_bytes());
        // The other client's entry goes when its association runs down.
        assert_eq!(s.rot_len(), 1);
        s.rundown(2);
        assert_eq!(s.rot_len(), 0);
        assert_eq!(ok(s.call(&IROT, 1, 2, &q.buf)), S_FALSE.to_le_bytes());
        // Bad flags.
        let mut wr = Writer::new();
        put_blob(&mut wr, b"k");
        put_blob(&mut wr, b"o");
        put_blob(&mut wr, b"m");
        wr.u32(0);
        wr.u32(0);
        wr.u32(0x10);
        let out = ok(s.call(&IROT, 1, 0, &wr.buf));
        assert_eq!(&out[out.len() - 4..], E_INVALIDARG.to_le_bytes());
    }

    /// A tower as rpcrt4's TowerConstruct builds it: interface, NDR, then protocol floors.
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
        l.extend_from_slice(&crate::pdu::NDR20);
        l.extend_from_slice(&2u16.to_le_bytes());
        floor(&l, &[0, 0]);
        for (id, rhs) in protocols {
            floor(&[*id], rhs);
        }
        t
    }

    #[test]
    fn endpoint_mapper_insert_map_delete() {
        let s = Rpcss::new(1);
        let atsvc = IfaceId {
            uuid: crate::pdu::uuid("86d35949-83c9-4044-b424-db363231fd0c"),
            major: 1,
            minor: 0,
        };
        let np = tower(
            &atsvc,
            &[(0x0b, &[0, 0]), (0x0f, b"\\pipe\\atsvc\0"), (0x11, b"\0")],
        );
        let entries = |wr: &mut Writer| {
            wr.u32(1);
            wr.u32(1);
            wr.guid(&[0; 16]);
            wr.u32(0);
            wr.u32(5);
            wr.bytes(b"task\0");
            wr.align(4);
            put_blob(wr, &np);
        };
        let mut wr = Writer::new();
        entries(&mut wr);
        wr.u32(1); // replace
        assert_eq!(ok(s.call(&EPM, 1, 0, &wr.buf)), [0, 0, 0, 0]);
        // Map with an empty-endpoint tower of the same protocol stack.
        let map = |t: &[u8]| {
            let mut wr = Writer::new();
            wr.ptr(false);
            wr.ptr(true);
            put_blob(&mut wr, t);
            wr.ctx(&Ctx::NULL);
            wr.u32(4);
            let out = ok(s.call(&EPM, 1, 3, &wr.buf));
            let mut r = Reader::new(&out);
            assert!(r.ctx().unwrap().is_null());
            let n = r.u32().unwrap();
            assert_eq!((r.u32(), r.u32(), r.u32()), (Ok(4), Ok(0), Ok(n)));
            let mut towers = vec![];
            for _ in 0..n {
                assert!(r.ptr().unwrap());
            }
            for _ in 0..n {
                towers.push(blob(&mut r).unwrap());
            }
            (towers, r.u32().unwrap())
        };
        let query = tower(&atsvc, &[(0x0b, &[0, 0]), (0x0f, b"\0"), (0x11, b"\0")]);
        assert_eq!(map(&query), (vec![np.clone()], 0));
        // Another protocol stack (ncalrpc) or interface version does not match.
        let lrpc = tower(&atsvc, &[(0x0c, &[0, 0]), (0x10, b"\0")]);
        assert_eq!(map(&lrpc).0.len(), 0);
        let v2 = IfaceId { major: 2, ..atsvc };
        assert_eq!(
            map(&tower(
                &v2,
                &[(0x0b, &[0, 0]), (0x0f, b"\0"), (0x11, b"\0")]
            ))
            .0
            .len(),
            0
        );
        assert_eq!(map(b"\x01\x00"), (vec![], RPC_S_INVALID_ARG));
        // Delete, then delete again: not registered.
        let mut wr = Writer::new();
        entries(&mut wr);
        assert_eq!(ok(s.call(&EPM, 1, 1, &wr.buf)), [0, 0, 0, 0]);
        assert_eq!(
            ok(s.call(&EPM, 1, 1, &wr.buf)),
            EPT_S_NOT_REGISTERED.to_le_bytes()
        );
        assert_eq!(map(&query).0.len(), 0);
        // ept_lookup is a gap (fault); ept_inq_object answers "can't perform".
        assert_eq!(s.call(&EPM, 1, 2, &[]), Reply::Fault(NCA_S_OP_RNG_ERROR));
        assert_eq!(
            &ok(s.call(&EPM, 1, 5, &[]))[16..],
            EPT_S_CANT_PERFORM_OP.to_le_bytes()
        );
    }

    fn last_u32(out: &[u8]) -> u32 {
        u32::from_le_bytes(out[out.len() - 4..].try_into().unwrap())
    }

    /// Guest calls cannot grow the class registry, the running object table (per client) or
    /// the endpoint map past their caps; a call at the cap fails with Windows' error for it,
    /// and space freed by a revoke, a rundown or a delete is usable again.
    #[test]
    fn registrations_are_capped() {
        let s = Rpcss::new(1);
        // irpcss: E_OUTOFMEMORY past MAX_CLASSES, room again after a revoke
        let reg = || {
            let mut wr = Writer::new();
            wr.guid(&[9; 16]);
            wr.u32(1);
            wr.ptr(true);
            put_blob(&mut wr, b"OBJREF");
            ok(s.call(&IRPCSS, 1, 0, &wr.buf))
        };
        for _ in 0..MAX_CLASSES {
            assert_eq!(last_u32(&reg()), S_OK);
        }
        let full = reg();
        assert_eq!(
            (&full[..4], last_u32(&full)),
            (&[0u8; 4][..], E_OUTOFMEMORY)
        );
        let mut wr = Writer::new();
        wr.u32(1);
        ok(s.call(&IRPCSS, 1, 1, &wr.buf));
        assert_eq!(last_u32(&reg()), S_OK);

        // irot: MAX_ROT_PER_CLIENT per association; another client still registers; a
        // rundown frees the client's entries
        let rot = |assoc: u32| {
            let mut wr = Writer::new();
            put_blob(&mut wr, b"k");
            put_blob(&mut wr, b"o");
            put_blob(&mut wr, b"m");
            wr.u32(0);
            wr.u32(0);
            wr.u32(0);
            ok(s.call(&IROT, assoc, 0, &wr.buf))
        };
        for _ in 0..MAX_ROT_PER_CLIENT {
            assert_ne!(last_u32(&rot(1)), E_OUTOFMEMORY);
        }
        let full = rot(1);
        assert_eq!(last_u32(&full), E_OUTOFMEMORY);
        let mut r = Reader::new(&full);
        assert_eq!((r.u32(), r.ctx()), (Ok(0), Ok(Ctx::NULL)));
        assert_ne!(last_u32(&rot(2)), E_OUTOFMEMORY);
        s.rundown(1);
        assert_ne!(last_u32(&rot(1)), E_OUTOFMEMORY);
        // clients naming new association groups still stop at MAX_ROT in all
        let mut assoc = 10;
        while s.rot_len() < MAX_ROT {
            assoc += 1;
            for _ in 0..MAX_ROT_PER_CLIENT.min(MAX_ROT - s.rot_len()) {
                assert_ne!(last_u32(&rot(assoc)), E_OUTOFMEMORY);
            }
        }
        assert_eq!(last_u32(&rot(assoc + 1)), E_OUTOFMEMORY);
        // and at MAX_TABLE_BYTES of data, whatever the count
        let t = Rpcss::new(2);
        let big = vec![7u8; MAX_BLOB];
        let mut wr = Writer::new();
        for _ in 0..3 {
            put_blob(&mut wr, &big);
        }
        wr.u32(0);
        wr.u32(0);
        wr.u32(0);
        let fits = MAX_TABLE_BYTES / (3 * MAX_BLOB);
        for i in 0..fits {
            let out = ok(t.call(&IROT, 1 + i as u32 / 1000, 0, &wr.buf));
            assert_ne!(last_u32(&out), E_OUTOFMEMORY, "{i}");
        }
        assert_eq!(last_u32(&ok(t.call(&IROT, 99, 0, &wr.buf))), E_OUTOFMEMORY);

        // epm: EPT_S_CANT_PERFORM_OP past MAX_EPT entries in all, room again after a delete
        let np = tower(
            &EPM,
            &[(0x0b, &[0, 0]), (0x0f, b"\\pipe\\x\0"), (0x11, b"\0")],
        );
        let entries = |op: u16, objects: std::ops::Range<u32>| {
            let mut wr = Writer::new();
            let n = objects.len() as u32;
            wr.u32(n);
            wr.u32(n);
            for o in objects.clone() {
                let mut g = [0u8; 16];
                g[..4].copy_from_slice(&o.to_le_bytes());
                wr.guid(&g);
                wr.u32(0);
                wr.u32(0);
            }
            for _ in objects {
                put_blob(&mut wr, &np);
            }
            if op == 0 {
                wr.u32(0);
            }
            last_u32(&ok(s.call(&EPM, 1, op, &wr.buf)))
        };
        for k in 0..(MAX_EPT as u32 / 512) {
            assert_eq!(entries(0, 1 + 512 * k..1 + 512 * (k + 1)), 0);
        }
        let past = MAX_EPT as u32 + 1;
        assert_eq!(entries(0, past..past + 1), EPT_S_CANT_PERFORM_OP);
        assert_eq!(entries(1, 1..2), 0);
        assert_eq!(entries(0, past..past + 1), 0);
    }

    #[test]
    fn towers_are_parsed_defensively() {
        assert_eq!(tower_key(&[]), None);
        assert_eq!(tower_key(&[3, 0, 255, 255]), None);
        let t = tower(&EPM, &[(0x0b, &[0, 0]), (0x0f, b"x\0")]);
        let k = tower_key(&t).unwrap();
        assert_eq!((k.iface, k.major, k.minor), (EPM.uuid, 3, 0));
        assert_eq!(k.protocols, [0x0b, 0x0f]);
        assert_eq!(tower_key(&t[..t.len() - 1]), None);
        // rpcrt4 writes "5 floors" even for ncalrpc's four (schedsvc's RpcEpRegister).
        let mut lrpc = tower(&EPM, &[(0x0c, &[0, 0]), (0x10, b"atsvc\0")]);
        lrpc[0] = 5;
        assert_eq!(tower_key(&lrpc).unwrap().protocols, [0x0c, 0x10]);
        let mut short = tower(&EPM, &[]);
        short[0] = 5;
        assert_eq!(tower_key(&short), None);
    }
}
