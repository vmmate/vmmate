// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - include/wine/plugplay.idl
//   Copyright (C) 2020 Zebediah Figura for CodeWeavers
// - programs/plugplay/main.c
//   Copyright 2011 Hans Leidekker for CodeWeavers
//! Device-event fan-out (`57c680ac-7bce-4f39-97fd-ffea566754d5` on `\pipe\wine_plugplay`,
//! Wine's `include/wine/plugplay.idl`): ntoskrnl sends device arrivals/removals, sechost's
//! `RegisterDeviceNotification` thread listens. Plug and Play's other job in Wine, a
//! `WM_DEVICECHANGE` broadcast, needs user32 (a desktop) in this process and is left out:
//! the lean profile runs no PlugPlay at all, so nothing here regresses (and a listener still
//! gets every event).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use crate::ndr::{BadStub, Ctx, Reader, Result as NdrResult, Writer};
use crate::pdu::{IfaceId, NCA_S_OP_RNG_ERROR, Reply, uuid};

pub const IFACE: IfaceId = IfaceId {
    uuid: uuid("57c680ac-7bce-4f39-97fd-ffea566754d5"),
    major: 0,
    minor: 0,
};

/// Events queued per listener before the oldest are dropped (a listener that never reads
/// must not grow this process).
const MAX_QUEUE: usize = 256;
/// Largest event payload accepted (DEV_BROADCAST_* structures are small).
const MAX_EVENT: usize = 16 << 10;

#[derive(Clone)]
struct Event {
    code: u32,
    path: Vec<u16>,
    data: Vec<u8>,
}

struct Listener {
    assoc: u32,
    queue: VecDeque<Event>,
}

#[derive(Default)]
pub struct PlugPlay {
    listeners: Mutex<BTreeMap<[u8; 16], Listener>>,
    cv: Condvar,
    next: Mutex<u64>,
    nonce: u64,
    /// How often a blocked get_event checks that its client is still there.
    poll: Duration,
}

impl PlugPlay {
    pub fn new(nonce: u64, poll: Duration) -> Self {
        Self {
            nonce,
            poll,
            ..Default::default()
        }
    }

    pub fn call(&self, assoc: u32, op: u16, stub: &[u8], alive: &dyn Fn() -> bool) -> Reply {
        let mut r = Reader::new(stub);
        let mut wr = Writer::new();
        crate::trace!("plugplay", "opnum {op} ({} bytes)", stub.len());
        let res: NdrResult<bool> = (|| {
            match op {
                // plugplay_register_listener() -> context handle
                0 => {
                    let mut n = self.next.lock().unwrap();
                    *n += 1;
                    let mut id = [0u8; 16];
                    id[..8].copy_from_slice(&self.nonce.to_le_bytes());
                    id[8..].copy_from_slice(&n.to_le_bytes());
                    self.listeners.lock().unwrap().insert(
                        id,
                        Listener {
                            assoc,
                            queue: VecDeque::new(),
                        },
                    );
                    wr.ctx(&Ctx {
                        attributes: 0,
                        uuid: id,
                    });
                }
                // plugplay_get_event(handle, [out,string] path, [out,size_is(,*size)] data,
                //   [out] size) -> code; blocks until an event arrives
                1 => {
                    let h = r.ctx()?;
                    match self.wait(assoc, &h, alive) {
                        Some(ev) => {
                            wr.ptr(true);
                            wr.wstr(&ev.path);
                            wr.ptr(true);
                            wr.conformant_bytes(&ev.data);
                            wr.u32(ev.data.len() as u32);
                            wr.u32(ev.code);
                        }
                        // Unknown handle or client gone: an error the caller stops on.
                        None => return Err(BadStub),
                    }
                }
                // plugplay_unregister_listener(handle)
                2 => {
                    let h = r.ctx()?;
                    let mut l = self.listeners.lock().unwrap();
                    if l.get(&h.uuid).is_some_and(|x| x.assoc == assoc) {
                        l.remove(&h.uuid);
                    }
                    drop(l);
                    self.cv.notify_all();
                }
                // plugplay_send_event([string] path, code, [size_is(size)] data, size)
                3 => {
                    let path = r.wstr()?;
                    let code = r.u32()?;
                    let data = r.conformant_bytes()?.to_vec();
                    let size = r.u32()? as usize;
                    if size != data.len() || size > MAX_EVENT {
                        return Err(BadStub);
                    }
                    self.send(Event { code, path, data });
                }
                _ => return Ok(false),
            }
            Ok(true)
        })();
        match res {
            Ok(true) => Reply::Ok(wr.buf),
            Ok(false) => {
                crate::log::gap("plugplay", &format!("opnum{op}"));
                Reply::Fault(NCA_S_OP_RNG_ERROR)
            }
            Err(e) => e.into(),
        }
    }

    fn send(&self, ev: Event) {
        let mut l = self.listeners.lock().unwrap();
        for x in l.values_mut() {
            if x.queue.len() >= MAX_QUEUE {
                x.queue.pop_front();
            }
            x.queue.push_back(ev.clone());
        }
        drop(l);
        self.cv.notify_all();
    }

    fn wait(&self, assoc: u32, h: &Ctx, alive: &dyn Fn() -> bool) -> Option<Event> {
        let mut l = self.listeners.lock().unwrap();
        loop {
            let x = l.get_mut(&h.uuid).filter(|x| x.assoc == assoc)?;
            if let Some(ev) = x.queue.pop_front() {
                return Some(ev);
            }
            let (g, timeout) = self.cv.wait_timeout(l, self.poll).unwrap();
            l = g;
            if timeout.timed_out() && !alive() {
                // The client went away while we waited: its listener goes with it.
                l.remove(&h.uuid);
                return None;
            }
        }
    }

    /// The client association is gone: drop its listeners (and wake their waiters).
    pub fn rundown(&self, assoc: u32) {
        self.listeners
            .lock()
            .unwrap()
            .retain(|_, x| x.assoc != assoc);
        self.cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ndr::w;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn register(p: &PlugPlay, assoc: u32) -> Ctx {
        match p.call(assoc, 0, &[], &|| true) {
            Reply::Ok(b) => Reader::new(&b).ctx().unwrap(),
            f => panic!("{f:?}"),
        }
    }

    fn send(p: &PlugPlay, code: u32, data: &[u8]) {
        let mut wr = Writer::new();
        wr.wstr(&w(""));
        wr.u32(code);
        wr.conformant_bytes(data);
        wr.u32(data.len() as u32);
        assert_eq!(p.call(9, 3, &wr.buf, &|| true), Reply::Ok(vec![]));
    }

    #[test]
    fn events_fan_out_to_every_listener() {
        let p = Arc::new(PlugPlay::new(5, Duration::from_millis(20)));
        let a = register(&p, 1);
        let b = register(&p, 2);
        assert_ne!(a, b);
        // A waiter blocks until an event is sent.
        let p2 = p.clone();
        let t = std::thread::spawn(move || {
            let mut wr = Writer::new();
            wr.ctx(&a);
            p2.call(1, 1, &wr.buf, &|| true)
        });
        std::thread::sleep(Duration::from_millis(50));
        send(&p, 0x8000, b"\x0c\0\0\0\x05\0\0\0");
        let out = match t.join().unwrap() {
            Reply::Ok(b) => b,
            f => panic!("{f:?}"),
        };
        let mut r = Reader::new(&out);
        assert!(r.ptr().unwrap());
        assert_eq!(r.wstr(), Ok(vec![]));
        assert!(r.ptr().unwrap());
        assert_eq!(r.conformant_bytes(), Ok(&b"\x0c\0\0\0\x05\0\0\0"[..]));
        assert_eq!((r.u32(), r.u32()), (Ok(8), Ok(0x8000)));
        // The other listener has it queued.
        let mut wr = Writer::new();
        wr.ctx(&b);
        assert!(matches!(p.call(2, 1, &wr.buf, &|| true), Reply::Ok(_)));
        // Handles are per association.
        assert_eq!(
            p.call(3, 1, &wr.buf, &|| true),
            Reply::Fault(crate::pdu::RPC_X_BAD_STUB_DATA)
        );
        // Unregister.
        assert_eq!(p.call(2, 2, &wr.buf, &|| true), Reply::Ok(vec![]));
        assert_eq!(p.listeners.lock().unwrap().len(), 1);
        p.rundown(1);
        assert!(p.listeners.lock().unwrap().is_empty());
    }

    #[test]
    fn a_waiter_whose_client_left_returns_and_queues_are_bounded() {
        let p = PlugPlay::new(5, Duration::from_millis(10));
        let a = register(&p, 1);
        let gone = AtomicBool::new(false);
        let mut wr = Writer::new();
        wr.ctx(&a);
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                gone.store(true, Ordering::SeqCst);
            });
            let alive = || !gone.load(Ordering::SeqCst);
            assert!(matches!(p.call(1, 1, &wr.buf, &alive), Reply::Fault(_)));
        });
        assert!(p.listeners.lock().unwrap().is_empty());
        let _b = register(&p, 2);
        for i in 0..(MAX_QUEUE as u32 + 10) {
            send(&p, i, &[1]);
        }
        let l = p.listeners.lock().unwrap();
        let q = &l.values().next().unwrap().queue;
        assert_eq!(q.len(), MAX_QUEUE);
        assert_eq!(q.front().unwrap().code, 10);
    }
}
