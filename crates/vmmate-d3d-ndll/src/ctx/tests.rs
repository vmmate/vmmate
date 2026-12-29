//! The rev-2 call skeleton end to end on an arena guest: LOCK waits, WAKE tails, FENCE slots and the
//! VIA_PRIVATE bit, through a device W3b's code creates on the process table.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use vmmate_d3d_w64abi::{NdllCallV2, Token, methods::METHODS, ret_code, tail, token_kind};

use super::call::{self, Site, Tails};
use crate::device::{Created, create_device};
use crate::exec::Drain;
use crate::guest::Arena;
use crate::slab::Slab;
use crate::table::TABLE;

const BASE: u32 = 0x10_0000;
const TEB: u32 = BASE;
const SLOTS: u32 = BASE + 0x1000;
const ESP: u32 = BASE + 0x800;
const TAILS: Tails = Tails {
    wait: 0x5000_0000,
    av: 0x5000_0010,
    wake: 0x5000_0020,
    tls: [1, 2],
    slots: SLOTS,
};

struct Rig {
    g: Arena,
    dev: Created,
    /// These tests read the process-wide wait slots back: one at a time.
    _one: std::sync::MutexGuard<'static, ()>,
}

fn rig() -> Rig {
    static ONE: Mutex<()> = Mutex::new(());
    let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    call::set_tails(TAILS);
    let g = Arena::new(BASE, 0x4_0000);
    let dir = (0..200).map(|i| 0x7000_0000 + 4 * i).collect();
    let slab = Arc::new(Mutex::new(Slab::new(BASE + 0x3000, 0x3_d000, dir).unwrap()));
    let dev = create_device(&TABLE, &g, &slab, &Drain, 0xb000, 0, true).unwrap();
    Rig { g, dev, _one: one }
}

fn id(name: &str) -> u16 {
    METHODS
        .iter()
        .position(|m| m.iface == "ID3D11DeviceContext" && m.name == name)
        .unwrap() as u16
}

fn tls(g: &Arena, i: usize) -> u32 {
    g.peek_u32(TEB + 0xe10 + 4 * TAILS.tls[i])
}

/// WaitSlot i: (seq, kind, word, value, handle).
fn slot(g: &Arena, i: u32) -> (u32, u32, u64, u64, u64) {
    let at = SLOTS + 32 * i;
    let q = |o: u32| u64::from(g.peek_u32(at + o)) | u64::from(g.peek_u32(at + o + 4)) << 32;
    (g.peek_u32(at), g.peek_u32(at + 4), q(8), q(16), q(24))
}

/// ClearState on the rig's immediate context, the way the dispatcher calls it.
fn clear_state(r: &Rig, teb: u32, via_private: bool) -> (u32, NdllCallV2) {
    let face = r.dev.context.unwrap().1;
    r.g.poke(ESP + 4, &face.to_le_bytes());
    let mut c = NdllCallV2 {
        teb32: u64::from(teb),
        esp: u64::from(ESP),
        ..Default::default()
    };
    let rc = super::methods::call(&r.g, id("ClearState"), &mut c, via_private).unwrap();
    (rc, c)
}

#[test]
fn plain_call_returns() {
    let r = rig();
    let (rc, c) = clear_state(&r, TEB, false);
    assert_eq!(rc, ret_code::RETURN);
    assert_eq!(c.pop, 4);
}

#[test]
fn contended_lock_waits_then_the_unlocking_call_wakes() {
    let r = rig();
    let domain = TABLE.peek(r.dev.device).unwrap().domain;
    let word = domain.word().addr();
    let guard = TABLE.try_lock(domain, Duration::ZERO).ok().unwrap();
    let (rc, c) = clear_state(&r, TEB, true);
    assert_eq!(rc, ret_code::TAIL);
    assert_eq!(c.target, u64::from(TAILS.wait));
    let id = id("ClearState");
    assert_eq!(
        tls(&r.g, 0),
        tail::word0(tail::WAIT, 0, id) | tail::VIA_PRIVATE
    );
    let tok = Token(tls(&r.g, 1));
    assert_eq!(tok.kind(), token_kind::LOCK);
    let (seq, kind, w, value, _) = slot(&r.g, tok.slot());
    assert_eq!(
        (seq, kind, w, value),
        (tok.seq(), token_kind::LOCK, word, 3)
    );
    drop(guard);
    // The holder's unlock saw CONTENDED; its thread's next returning call ends with the WAKE tail.
    let (rc, c) = clear_state(&r, TEB, false);
    assert_eq!(rc, ret_code::TAIL);
    assert_eq!(c.target, u64::from(TAILS.wake));
    assert_eq!(tls(&r.g, 0), tail::wake_word0(tok.slot(), false, id));
    assert_eq!(tls(&r.g, 1), c.eax);
    assert_eq!(slot(&r.g, tok.slot()).2, word);
    let (rc, _) = clear_state(&r, TEB, false);
    assert_eq!(rc, ret_code::RETURN, "one wake per unlock");
}

#[test]
fn fence_wait_writes_its_slot_and_carries_a_pending_wake() {
    let r = rig();
    let teb = TEB;
    let tok = call::register(&r.g, teb, token_kind::FENCE, 77, 0x1234).unwrap();
    let (seq, kind, _, value, handle) = slot(&r.g, tok.slot());
    assert_eq!(
        (seq, kind, value, handle),
        (tok.seq(), token_kind::FENCE, 77, 0x1234)
    );
    let domain = TABLE.peek(r.dev.device).unwrap().domain;
    let guard = TABLE.try_lock(domain, Duration::ZERO).ok().unwrap();
    domain.word().get().fetch_or(
        vmmate_d3d_w64abi::lock_word::CONTENDED,
        std::sync::atomic::Ordering::SeqCst,
    );
    drop(guard);
    let id = id("ClearState");
    let mut c = NdllCallV2 {
        teb32: u64::from(teb),
        ..Default::default()
    };
    let site = Site::of(id, &c, false);
    let carried = call::carried_wakes();
    assert_eq!(
        call::tail_wait(&r.g, site, &mut c, Some(tok)),
        ret_code::TAIL
    );
    assert!(call::carried_wakes() > carried);
    assert_eq!(c.target, u64::from(TAILS.wait));
    assert_eq!(Token(tls(&r.g, 1)), tok);
    assert_eq!(call::tail_wait(&r.g, site, &mut c, None), ret_code::TAIL);
    assert_eq!(
        Token(tls(&r.g, 1)),
        Token::STALE,
        "no slot: the stub yields and retries"
    );
    assert_eq!(
        call::finish(&r.g, site, &mut c, 5),
        ret_code::TAIL,
        "the carried wake goes out"
    );
    assert_eq!(c.target, u64::from(TAILS.wake));
    assert_eq!(call::finish(&r.g, site, &mut c, 5), ret_code::RETURN);
}

/// G24: a budget change's duplicate rides the thread's next returning call as a WAKE tail with an
/// EVENT slot (no lock word); a lock wake due on that call goes first and the event waits for the
/// next. After Unregister its CLOSE waits until the thread that carried the EVENT called again.
#[test]
fn a_budget_change_rides_the_next_return_as_an_event_slot() {
    use vmmate_d3d_w64abi::slot_kind;
    let r = rig();
    let id = id("ClearState");
    let mut c = NdllCallV2 {
        teb32: u64::from(TEB),
        ..Default::default()
    };
    let site = Site::of(id, &c, false);
    let own = call::register(&r.g, TEB, token_kind::FENCE, 0, 0)
        .unwrap()
        .slot();
    crate::budget::note_live((0, 0));
    let cookie = crate::budget::register(7, 0x88).unwrap();
    assert_eq!(call::finish(&r.g, site, &mut c, 5), ret_code::RETURN);
    crate::budget::note_live((1, 0));
    call::carry_for_tests(0x1_0000_0040);
    assert_eq!(call::finish(&r.g, site, &mut c, 5), ret_code::TAIL);
    assert_eq!(slot(&r.g, own).1, token_kind::LOCK, "the lock wake first");
    assert_eq!(slot(&r.g, own).2, 0x1_0000_0040);
    assert_eq!(call::finish(&r.g, site, &mut c, 6), ret_code::TAIL);
    assert_eq!(c.target, u64::from(TAILS.wake));
    assert_eq!(tls(&r.g, 0), tail::wake_word0(own, false, id));
    assert_eq!(tls(&r.g, 1), 6);
    let (_, kind, word, value, handle) = slot(&r.g, own);
    assert_eq!((kind, word, value, handle), (slot_kind::EVENT, 0, 0x88, 0));
    assert_eq!(
        call::finish(&r.g, site, &mut c, 5),
        ret_code::RETURN,
        "one SetEvent per change"
    );
    crate::budget::unregister(cookie);
    assert_eq!(
        call::finish(&r.g, site, &mut c, 5),
        ret_code::RETURN,
        "the EVENT tail may still be in flight"
    );
    crate::budget::landed(crate::calltls::CallTls::here(), TEB);
    assert_eq!(call::finish(&r.g, site, &mut c, 7), ret_code::TAIL);
    let (_, kind, word, value, _) = slot(&r.g, own);
    assert_eq!((kind, word, value), (slot_kind::CLOSE, 0, 0x88));
    assert_eq!(tls(&r.g, 1), 7);
    assert_eq!(call::finish(&r.g, site, &mut c, 5), ret_code::RETURN);
}

/// A fault in validate tails to the AV stub and leaves the stream untouched: nothing reached the
/// recorder before the guest read failed (B6).
#[test]
fn a_faulting_argument_tails_with_the_stream_untouched() {
    let r = rig();
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let flush = || {
        let mut guard = crate::device::lock_of(&TABLE, r.dev.device)
            .ok()
            .flatten()
            .unwrap();
        let (st, _) = crate::device::parts(&mut guard).unwrap();
        st.recorder.as_mut().unwrap().flush();
    };
    {
        let mut guard = crate::device::lock_of(&TABLE, r.dev.device)
            .ok()
            .flatten()
            .unwrap();
        let (st, _) = crate::device::parts(&mut guard).unwrap();
        let rec = st.recorder.as_mut().unwrap();
        let s2 = seen.clone();
        let kick = rec
            .drain_kick_with(move |_, _| {
                s2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .unwrap();
        rec.set_kick(kick);
    }
    flush();
    let before = seen.load(std::sync::atomic::Ordering::SeqCst);
    let face = r.dev.context.unwrap().1;
    let bad = 0x7000_0000u32;
    let words = [face, 0, 2, bad, bad, bad];
    let mut b = Vec::new();
    for w in words {
        b.extend_from_slice(&w.to_le_bytes());
    }
    r.g.poke(ESP + 4, &b);
    let mut c = NdllCallV2 {
        teb32: u64::from(TEB),
        esp: u64::from(ESP),
        ..Default::default()
    };
    let rc = super::methods::call(&r.g, id("IASetVertexBuffers"), &mut c, false).unwrap();
    assert_eq!(rc, ret_code::TAIL);
    assert_eq!(c.target, u64::from(TAILS.av));
    assert_eq!(tls(&r.g, 1), bad);
    flush();
    assert_eq!(
        seen.load(std::sync::atomic::Ordering::SeqCst),
        before,
        "no command was recorded"
    );
}

/// Contract rev 2.4: TLS indices 64-1087 live in TlsExpansionSlots, whose array the TEB points to.
#[test]
fn tail_words_reach_tls_expansion_slots() {
    let r = rig();
    assert_eq!(call::tls_word(&r.g, TEB, 5), Some(TEB + 0xe10 + 20));
    r.g.poke(TEB + 0xf94, &0u32.to_le_bytes());
    assert_eq!(
        call::tls_word(&r.g, TEB, 70),
        None,
        "no expansion array yet"
    );
    let arr = BASE + 0x2f00;
    r.g.poke(TEB + 0xf94, &arr.to_le_bytes());
    assert_eq!(call::tls_word(&r.g, TEB, 64), Some(arr));
    assert_eq!(call::tls_word(&r.g, TEB, 1087), Some(arr + 4 * 1023));
    assert_eq!(call::tls_word(&r.g, TEB, 1088), None);
}

/// V2: a second fault at the same address and kind (the AV stub's touch did not cure it) tails to
/// the AV stub again, which raises the access violation (contract rev 2.6; a DECLINE would answer
/// DXGI_ERROR_DEVICE_REMOVED for a native object).
#[test]
fn a_repeated_fault_tails_to_the_av_stub_again() {
    let r = rig();
    let face = r.dev.context.unwrap().1;
    let bad = 0x7000_0000u32;
    let mut b = Vec::new();
    for w in [face, 0, 2, bad, bad, bad] {
        b.extend_from_slice(&w.to_le_bytes());
    }
    r.g.poke(ESP + 4, &b);
    let teb = TEB + 0x40;
    let issue = || {
        let mut c = NdllCallV2 {
            teb32: u64::from(teb),
            esp: u64::from(ESP),
            ..Default::default()
        };
        super::methods::call(&r.g, id("IASetVertexBuffers"), &mut c, false).unwrap()
    };
    for _ in 0..3 {
        assert_eq!(issue(), ret_code::TAIL, "the same fault again");
    }
}

/// More threads than wait slots: the least recently used slot is reclaimed, so a new thread still
/// gets one, and a thread that keeps calling keeps its own.
#[test]
fn wait_slots_are_reclaimed_for_new_threads() {
    let r = rig();
    let keep = TEB + 0x10_0000;
    let mine = call::register(&r.g, keep, token_kind::FENCE, 1, 0)
        .unwrap()
        .slot();
    for i in 0..300u32 {
        let teb = 0x4000_0000 + (i << 12);
        assert!(
            call::register(&r.g, teb, token_kind::FENCE, 1, 0).is_some(),
            "thread {i}"
        );
        if i % 64 == 0 {
            assert_eq!(
                call::register(&r.g, keep, token_kind::FENCE, 1, 0)
                    .unwrap()
                    .slot(),
                mine
            );
        }
    }
}

/// A private F32 call that tails WAKE (a wake carried from an earlier call)
/// still fills its result buffer, which the stub's x86 body loads after the wake stub returns.
#[test]
fn a_private_call_that_tails_wake_fills_its_result_buffer() {
    const OUT: u32 = BASE + 0x900;
    let r = rig();
    let face = r.dev.context.unwrap().1;
    r.g.poke(
        ESP,
        &[0xdead_beefu32, face, 0].map(u32::to_le_bytes).concat(),
    );
    r.g.poke(OUT, &[0xffu8; 8]);
    let id = METHODS
        .iter()
        .position(|m| m.name == "GetResourceMinLOD")
        .unwrap();
    call::carry_for_tests(u64::from(BASE + 0x40));
    let mut c = NdllCallV2 {
        teb32: u64::from(TEB),
        args: [id as u64, u64::from(ESP), u64::from(OUT), 0],
        ..Default::default()
    };
    let rc = crate::abi::entry(
        &TABLE,
        &r.g,
        &crate::abi::Process::new(),
        Some(&Drain),
        crate::abi::PRIVATE_ID,
        &mut c,
        &|_| true,
        true,
        crate::dispatch::handler_for::<Arena>,
    );
    assert_eq!(rc, ret_code::TAIL, "the carried wake goes out");
    assert_eq!(c.target, u64::from(TAILS.wake));
    assert_eq!(r.g.peek(OUT, 8), u64::from(c.eax).to_le_bytes());
}
