//! The four phases of a context call (A' items 6 and 7, B5 and B6). [Cx::new] and the Cx readers are
//! validate: every guest read (stack arguments, arrays, structs, faces) through [Guest], before any
//! lock and with nothing reserved, so a fault is a plain early return ([Stop::Fault]) that leaves
//! the stream untouched. [Cx::locked] is decide: the device's lock word with a bounded spin
//! ([Stop::Lock] on contention, for the wait stub); the body it runs reserves and commits.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use vmmate_d3d_w64abi::{
    LOCK_SPIN_NS, Method, NdllCallV2, Token, WaitSlot, access, answer, lock_word, methods::METHODS,
    ret_code, slab, slot_kind, tail, token_kind,
};

use super::world::World;
use crate::calltls::{CARRY_MAX, CallTls};
use crate::guest::{Fault, Guest};
use crate::table::{Contended, Handle, Kind, Peek, TABLE};

/// Why a call did not return normally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// A guest access faulted in validate: the AV stub touches the address and retries.
    Fault(Fault),
    /// The device lock stayed held past the spin: the wait stub waits on the word and retries.
    Lock(Contended),
    /// A stale, forged, foreign or wrong-kind object: E_INVALIDARG, or nothing for a void method.
    Invalid,
    /// The device is gone or removed: DXGI_ERROR_DEVICE_REMOVED, or nothing for a void method.
    Removed,
    /// The call must wait for GPU fence value (decided under the lock with [World::fence], nothing
    /// committed; the wait slot was written under the lock): the wait stub waits and retries.
    Fence(u64),
    /// The call needs ring or heap room, freed when fence value completes ([World::room]).
    Room(u64),
}

impl From<Fault> for Stop {
    fn from(f: Fault) -> Stop {
        Stop::Fault(f)
    }
}

/// Stack words a context method takes at most (this and 11 arguments; the widest context
/// methods, UpdateSubresource1 and CopySubresourceRegion1, take 8 and 9 arguments).
pub const MAX_WORDS: usize = 12;

#[cfg(test)]
thread_local! {
    /// Tests: the immediate context goes right after the next [Cx::new] of a device method found
    /// it, as when another thread gives back its last reference.
    pub(super) static DROP_IMMEDIATE: Cell<bool> = const { Cell::new(false) };
}

/// The device methods that run on the immediate context. It isn't held between [Cx::new] and
/// [Cx::locked], so methods::call runs such a call again when it has gone.
pub fn on_immediate(m: &Method) -> bool {
    m.iface == "ID3D11Device3" && matches!(m.name, "WriteToSubresource" | "ReadFromSubresource")
}

/// One call being validated: the method, its stack words and the context it is on.
pub struct Cx<'g, G: Guest> {
    pub guest: &'g G,
    pub site: Site,
    pub method: &'static Method,
    /// this, then the arguments (4-byte stack slots).
    pub words: [u32; MAX_WORDS],
    pub this: Handle,
    pub peek: Peek,
    /// The FENCE or ROOM token [Cx::locked] registered under the lock, for the wait tail.
    pub token: Cell<Option<Token>>,
}

impl<'g, G: Guest> Cx<'g, G> {
    /// Reads the call's stack words from esp + 4 and resolves this to a context of a live device.
    pub fn new(guest: &'g G, site: Site, call: &NdllCallV2) -> Result<Cx<'g, G>, Stop> {
        let method = METHODS.get(usize::from(site.id)).ok_or(Stop::Invalid)?;
        let n = usize::from(method.pop / 4);
        if n == 0 || n > MAX_WORDS {
            return Err(Stop::Invalid);
        }
        let esp = u32::try_from(call.esp).map_err(|_| Stop::Invalid)?;
        let at = esp.checked_add(4).ok_or(Stop::Invalid)?;
        let mut b = [0u8; MAX_WORDS * 4];
        guest.read(at, &mut b[..n * 4])?;
        let mut words = [0u32; MAX_WORDS];
        for (i, w) in words.iter_mut().enumerate().take(n) {
            *w = super::super::layout32::word(&b, i);
        }
        let (this, peek) = TABLE.resolve(guest, words[0]).ok_or(Stop::Invalid)?;
        let (this, peek) = if on_immediate(method) {
            if peek.kind != Kind::Device {
                return Err(Stop::Invalid);
            }
            let mut guard = TABLE
                .try_lock(peek.domain, Duration::from_nanos(u64::from(LOCK_SPIN_NS)))
                .map_err(Stop::Lock)?;
            let Some((st, objs)) = crate::device::parts(&mut guard) else {
                return Err(Stop::Removed);
            };
            if st.removed != 0 || st.recorder.is_none() {
                return Err(Stop::Removed);
            }
            if objs.kind(this) != Some(Kind::Device) {
                return Err(Stop::Invalid);
            }
            let imm =
                crate::device::ensure_immediate(guest, &mut guard).map_err(|_| Stop::Invalid)?;
            #[cfg(test)]
            if DROP_IMMEDIATE.with(std::cell::Cell::take)
                && let Some((_, mut objs)) = crate::device::parts(&mut guard)
            {
                objs.free(imm);
            }
            drop(guard);
            let p = TABLE.peek(imm).ok_or(Stop::Invalid)?;
            (imm, p)
        } else {
            if !matches!(peek.kind, Kind::Context | Kind::Deferred) {
                return Err(Stop::Invalid);
            }
            (this, peek)
        };
        Ok(Cx {
            guest,
            site,
            method,
            words,
            this,
            peek,
            token: Cell::new(None),
        })
    }

    /// Argument i (0 is the first after this).
    #[inline]
    pub fn arg(&self, i: usize) -> u32 {
        self.words.get(i + 1).copied().unwrap_or(0)
    }

    #[inline]
    pub fn arg_f32(&self, i: usize) -> f32 {
        f32::from_bits(self.arg(i))
    }

    /// The object behind interface pointer face: None for null; Invalid for anything that is not
    /// a live native object of this context's device.
    pub fn obj(&self, face: u32) -> Result<Option<Handle>, Stop> {
        if face == 0 {
            return Ok(None);
        }
        let (h, p) = TABLE.resolve(self.guest, face).ok_or(Stop::Invalid)?;
        if !std::ptr::eq(p.domain, self.peek.domain) {
            return Err(Stop::Invalid);
        }
        Ok(Some(h))
    }

    /// n interface pointers from the app's array at ptr (none when ptr is null), resolved.
    pub fn objs<const N: usize>(
        &self,
        ptr: u32,
        n: u32,
    ) -> Result<([Option<Handle>; N], usize), Stop> {
        let mut out = [None; N];
        let n = if ptr == 0 { 0 } else { (n as usize).min(N) };
        if n == 0 {
            return Ok((out, 0));
        }
        let mut faces = [0u32; N];
        self.words_at(ptr, &mut faces[..n])?;
        for (o, f) in out.iter_mut().zip(&faces[..n]) {
            *o = self.obj(*f)?;
        }
        Ok((out, n))
    }

    /// out.len() little-endian u32s at ptr.
    pub fn words_at(&self, ptr: u32, out: &mut [u32]) -> Result<(), Stop> {
        let mut b = [0u8; 4 * 128];
        for (k, chunk) in out.chunks_mut(128).enumerate() {
            let len = chunk.len() * 4;
            let at = ptr.checked_add(512 * k as u32).ok_or(Stop::Fault(Fault {
                addr: u32::MAX,
                write: false,
            }))?;
            self.guest.read(at, &mut b[..len])?;
            for (i, w) in chunk.iter_mut().enumerate() {
                *w = super::super::layout32::word(&b, i);
            }
        }
        Ok(())
    }

    /// bytes.len() bytes at ptr.
    pub fn read(&self, ptr: u32, bytes: &mut [u8]) -> Result<(), Stop> {
        Ok(self.guest.read(ptr, bytes)?)
    }

    /// Probes an output of len bytes at ptr by writing zeros (A' item 7, M1): write watches, guard
    /// pages and read-only outputs show up here, before anything is committed.
    pub fn probe_out(&self, ptr: u32, len: usize) -> Result<(), Stop> {
        let zeros = [0u8; 256];
        let mut at = ptr;
        let mut left = len;
        while left > 0 {
            let n = left.min(zeros.len());
            self.guest.write(at, &zeros[..n])?;
            at = at.wrapping_add(n as u32);
            left -= n;
        }
        Ok(())
    }

    /// Decide and commit: takes the device lock (spinning at most [LOCK_SPIN_NS]) and runs body on
    /// the context's state and the device's world. A wait the body decided ([World::fence],
    /// [World::room]) has its WaitSlot written here, before the lock is dropped (contract rev 2).
    pub fn locked<R>(
        &self,
        body: impl FnOnce(&mut super::State, &mut World<'_>) -> R,
    ) -> Result<R, Stop> {
        let mut guard = TABLE
            .try_lock(
                self.peek.domain,
                Duration::from_nanos(u64::from(LOCK_SPIN_NS)),
            )
            .map_err(Stop::Lock)?;
        let (st, objs) = guard.split();
        let crate::table::DomainState::Device(st) = st else {
            return Err(Stop::Removed);
        };
        if st.removed != 0 || st.recorder.is_none() {
            return Err(Stop::Removed);
        }
        let Some(mut w) = World::of(st, objs) else {
            return Err(Stop::Removed);
        };
        let mut state = match w.objs.get_mut(self.this, self.peek.kind) {
            Some(crate::objects::Obj::Context(c)) => c.state.take().ok_or(Stop::Invalid)?,
            _ => return Err(Stop::Invalid),
        };
        w.teb32 = self.site.teb32;
        let r = body(&mut state, &mut w);
        if let Some((kind, value)) = w.wait.take() {
            self.token.set(register(
                self.guest,
                self.site.teb32,
                kind,
                value,
                w.dev.wait_handle,
            ));
        }
        let dead = std::mem::take(&mut w.dead);
        for h in dead {
            super::world::destroy(&mut w, h);
        }
        if let Some(crate::objects::Obj::Context(c)) = w.objs.get_mut(self.this, self.peek.kind) {
            c.state = Some(state);
        }
        Ok(r)
    }
}

/// Where the provider's tails go: the i686 wait, AV and wake stubs, the two TLS slots of the tail
/// record, and the guest address of WaitSlot 0 (the process's slab + slab::WAIT_SLOTS). The probe
/// sets them once (rev 2.3: wait and av from the probe row's NdllCallV2.aux); the slab is one per
/// process, shared by its devices and factories. A call's own aux[0] (vmm_w64_wake) wins over wake.
#[derive(Clone, Copy, Debug, Default)]
pub struct Tails {
    pub wait: u32,
    pub av: u32,
    pub wake: u32,
    pub tls: [u32; 2],
    pub slots: u32,
}

static TAILS: OnceLock<Tails> = OnceLock::new();

pub fn set_tails(t: Tails) {
    let _ = TAILS.set(t);
}

/// Where a call came from: its method, its thread and whether it came through vmm_w64_call
/// (tail::VIA_PRIVATE: the stub then runs on that call's stack and pops 12).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Site {
    pub id: u16,
    pub teb32: u32,
    pub via_private: bool,
}

impl Site {
    pub fn of(id: u16, call: &NdllCallV2, via_private: bool) -> Site {
        Site {
            id,
            teb32: call.teb32 as u32,
            via_private,
        }
    }

    fn word0(self, kind: u32, access: u16) -> u32 {
        tail::word0(kind, access, self.id)
            | if self.via_private {
                tail::VIA_PRIVATE
            } else {
                0
            }
    }
}

/// TEB32's TlsSlots.
const TEB32_TLS: u32 = 0xe10;
const SEQ_MASK: u32 = 0x3f_ffff;

static TEBS: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];
static SEQ: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];
/// When each slot was last used (a process-wide tick), for reclaiming the least recently used one.
static STAMP: [std::sync::atomic::AtomicU64; 256] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 256];
static TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
/// Rev 2.9: the executor handle of a KICK the slot last carried, until the
/// owning thread's next call (its stub has run by then; 880 row 199 L1) or the next write. A slot reclaimed for another thread before its wake stub ran (so the stub reads
/// another thread's record) gets that kick done natively by the reclaimer: a Present is never lost.
static KICKED: [std::sync::atomic::AtomicU64; 256] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 256];
/// The native kick of [KICKED] entries (vmm_gpu_kick_async_known), set with the first KICK.
static NATIVE_KICK: OnceLock<unsafe extern "C" fn(u64)> = OnceLock::new();

/// The calling thread's wait slot (256 per process, by teb32). A slot is read by the stub right
/// after the tail that wrote it, so once all 256 are taken the least recently used one is reclaimed
/// for a new thread (threads come and go; nothing tells the provider a thread ended). alloc false:
/// only an existing slot.
fn slot_of(teb32: u32, alloc: bool) -> Option<u32> {
    let start = (teb32 >> 12) as usize % 256;
    let stamp = |s: usize| STAMP[s].store(TICK.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
    for i in 0..256 {
        let s = (start + i) % 256;
        match TEBS[s].load(Ordering::Acquire) {
            cur if cur == teb32 => {
                stamp(s);
                KICKED[s].store(0, Ordering::Release);
                return Some(s as u32);
            }
            0 if alloc
                && TEBS[s]
                    .compare_exchange(0, teb32, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok() =>
            {
                stamp(s);
                return Some(s as u32);
            }
            _ => {}
        }
    }
    if !alloc {
        return None;
    }
    for _ in 0..8 {
        let s = (0..256)
            .min_by_key(|&s| STAMP[s].load(Ordering::Relaxed))
            .unwrap_or(0);
        let cur = TEBS[s].load(Ordering::Acquire);
        if TEBS[s]
            .compare_exchange(cur, teb32, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            stamp(s);
            let h = KICKED[s].swap(0, Ordering::AcqRel);
            if h != 0
                && let Some(k) = NATIVE_KICK.get()
            {
                crate::exec::note_unplaced();
                // SAFETY: an executor handle a Present kicked for; unknown or detached ones are
                // ignored by libvmmate_display (handles are never reused).
                unsafe { k(h) };
            }
            return Some(s as u32);
        }
    }
    None
}

/// The calling thread's wait slot and the next sequence number of its tokens (22 bits, as Token
/// carries it, real ones from 1: Token::STALE has seq 0); None: no slot could be had.
fn wait_slot(teb32: u32) -> Option<(u32, u32)> {
    let s = slot_of(teb32, true)?;
    Some((
        s,
        SEQ[s as usize].fetch_add(1, Ordering::Relaxed) % SEQ_MASK + 1,
    ))
}

/// Writes WaitSlot slot in the guest slab through copy_out. False: no slab yet, or it faulted.
fn write_slot<G: Guest>(guest: &G, slot: u32, s: WaitSlot) -> bool {
    let Some(t) = TAILS.get().filter(|t| t.slots != 0) else {
        return false;
    };
    let mut b = [0u8; 28];
    b[0..4].copy_from_slice(&s.kind.to_le_bytes());
    b[4..12].copy_from_slice(&s.word.to_le_bytes());
    b[12..20].copy_from_slice(&s.value.to_le_bytes());
    b[20..28].copy_from_slice(&s.handle.to_le_bytes());
    let at = t
        .slots
        .wrapping_add(slot % slab::WAIT_SLOT_COUNT * std::mem::size_of::<WaitSlot>() as u32);
    // contract rev 2.8, seqlock style: seq 0, the payload, then the new seq (never 0); the reader
    // takes a slot only with the same non-zero seq before and after its copy
    if guest.write_u32(at, 0).is_err() {
        return false;
    }
    KICKED[(slot % slab::WAIT_SLOT_COUNT) as usize].store(
        if s.kind == slot_kind::KICK {
            s.handle
        } else {
            0
        },
        Ordering::Release,
    );
    std::sync::atomic::fence(Ordering::Release);
    if guest.write(at.wrapping_add(4), &b).is_err() {
        return false;
    }
    std::sync::atomic::fence(Ordering::Release);
    guest.write_u32(at, s.seq).is_ok()
}

/// Registers a FENCE or ROOM wait of the calling thread for fence value: writes its WaitSlot (call
/// it under the device lock, before the tail) and returns the token for the wait stub.
pub fn register<G: Guest>(
    guest: &G,
    teb32: u32,
    kind: u32,
    value: u64,
    handle: u64,
) -> Option<Token> {
    let (slot, seq) = wait_slot(teb32)?;
    let s = WaitSlot {
        seq,
        kind,
        word: 0,
        value,
        handle,
    };
    write_slot(guest, slot, s).then(|| Token::new(kind, slot, seq))
}

#[cfg(test)]
pub fn carry_for_tests(word: u64) {
    carry(CallTls::here(), word);
}

/// Adds word to the thread's carried wakes (once).
fn carry(th: &CallTls, word: u64) {
    if word == 0 {
        return;
    }
    let mut a = th.carry.get();
    if !a.contains(&word) {
        a.rotate_right(1);
        a[0] = word;
        th.carry.set(a);
    }
}

static CARRIED_WAKES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Unlock wakes carried to a later call so far (W4 puts it in a bstats column on the Mac: how often
/// a LOCK waiter sleeps one fence or room wait longer).
pub fn carried_wakes() -> u64 {
    CARRIED_WAKES.load(Ordering::Relaxed)
}

/// Keeps a pending unlock wake for the thread's next returning call (one tail per call). Rev 2.9:
/// a kick a Present deferred goes out natively (a call that tails another way never has one, as
/// Present commits last; this is the backstop).
fn carry_wake(th: &CallTls) {
    clear_host(th);
    if let Some(k) = crate::exec::take_kick(th) {
        k.native();
    }
    let w = crate::table::take_wake(th);
    if w != 0 {
        CARRIED_WAKES.fetch_add(1, Ordering::Relaxed);
        carry(th, w);
    }
}

/// The lock word this call must wake: its own unlock's, else the oldest carried one.
fn wake_due(th: &CallTls) -> u64 {
    let own = crate::table::take_wake(th);
    let mut a = th.carry.get();
    let w = if own != 0 {
        if let Some(i) = a.iter().position(|&x| x == own) {
            a[i..].rotate_left(1);
            a[CARRY_MAX - 1] = 0;
        }
        own
    } else {
        a.iter_mut()
            .rev()
            .find(|x| **x != 0)
            .map_or(0, std::mem::take)
    };
    th.carry.set(a);
    w
}

/// Writes the tail record into the caller's two TLS words and points call at the stub.
/// TEB32's TlsExpansionSlots pointer.
const TEB32_TLS_EXPANSION: u32 = 0xf94;

/// Contract rev 2.5: false when the thread cannot take a tail record yet (a TLS index past 63 and
/// no TlsExpansionSlots array), so the call declines before any state change; the x86 body sets
/// both indices and reissues it.
pub(crate) fn tls_ready<G: Guest>(guest: &G, teb32: u32) -> bool {
    TAILS
        .get()
        .is_none_or(|t| t.tls.iter().all(|&i| tls_word(guest, teb32, i).is_some()))
}

/// The guest address of TLS index i of the thread at teb (contract rev 2.4): TlsSlots below 64,
/// TlsExpansionSlots (its array's address read from the TEB) for 64-1087.
pub(crate) fn tls_word<G: Guest>(guest: &G, teb: u32, i: u32) -> Option<u32> {
    match i {
        0..64 => Some(teb.wrapping_add(TEB32_TLS + 4 * i)),
        64..1088 => {
            let base = guest.read_u32(teb.wrapping_add(TEB32_TLS_EXPANSION)).ok()?;
            (base != 0).then(|| base.wrapping_add(4 * (i - 64)))
        }
        _ => None,
    }
}

fn tail<G: Guest>(guest: &G, call: &mut NdllCallV2, target: u32, word0: u32, word1: u32) -> u32 {
    let Some(t) = TAILS.get().filter(|_| target != 0) else {
        return ret_code::DECLINE;
    };
    let Ok(teb) = u32::try_from(call.teb32) else {
        return ret_code::DECLINE;
    };
    let (Some(w0), Some(w1)) = (
        tls_word(guest, teb, t.tls[0]),
        tls_word(guest, teb, t.tls[1]),
    ) else {
        return ret_code::DECLINE;
    };
    if guest.write_u32(w0, word0).is_err() || guest.write_u32(w1, word1).is_err() {
        return ret_code::DECLINE;
    }
    call.target = u64::from(target);
    ret_code::TAIL
}

/// A fault in validate: the AV stub touches the address and retries the method.
pub fn tail_av<G: Guest>(guest: &G, site: Site, call: &mut NdllCallV2, f: Fault) -> u32 {
    carry_wake(CallTls::of(call));
    let access = if f.write { access::WRITE } else { access::READ };
    // a second fault at the same address and kind (the touch did not cure it) comes back here too:
    // the AV stub raises STATUS_ACCESS_VIOLATION on a repeat (W2 tail_body); a DECLINE would answer
    // DXGI_ERROR_DEVICE_REMOVED for a native object
    let av = TAILS.get().map_or(0, |t| t.av);
    tail(guest, call, av, site.word0(tail::AV, access), f.addr)
}

/// The device lock stayed held (try_lock set CONTENDED): the wait stub sleeps in RtlWaitOnAddress
/// while the word still holds HELD | CONTENDED, then retries. The holder's unlock wakes it with a
/// WAKE tail. No lock is held here; the slot is the thread's own.
pub fn tail_lock<G: Guest>(guest: &G, site: Site, call: &mut NdllCallV2, c: Contended) -> u32 {
    carry_wake(CallTls::of(call));
    let token = wait_slot(site.teb32).and_then(|(slot, seq)| {
        let s = WaitSlot {
            seq,
            kind: token_kind::LOCK,
            word: c.word,
            value: u64::from(lock_word::HELD | lock_word::CONTENDED),
            handle: 0,
        };
        write_slot(guest, slot, s).then(|| Token::new(token_kind::LOCK, slot, seq))
    });
    tail_wait(guest, site, call, token)
}

/// A FENCE, ROOM or LOCK wait whose slot was written (a FENCE or ROOM one by [register], under the
/// lock): the wait stub waits and retries. No token (no free slot, no slab): Token::STALE, so the
/// stub yields (SwitchToThread) and retries (contract rev 2.6).
pub fn tail_wait<G: Guest>(
    guest: &G,
    site: Site,
    call: &mut NdllCallV2,
    token: Option<Token>,
) -> u32 {
    carry_wake(CallTls::of(call));
    let token = token.unwrap_or(Token::STALE);
    let wait = TAILS.get().map_or(0, |t| t.wait);
    tail(guest, call, wait, site.word0(tail::WAIT, 0), token.0)
}

/// A call returns eax: RETURN, or a WAKE tail when its unlock (or an earlier call's) saw a LOCK
/// waiter. The wake slot carries the lock word; word 1 carries eax.
///
/// Rev 2.9: a Present that deferred its kick ([crate::exec::defer_kick]) ends with a WAKE tail
/// whose slot is a KICK: the stub runs magic_gpu_kick_async(handle, hwnd) on this Wine thread (and
/// wakes the lock word when there is one). Without a slot the kick goes out natively, unplaced.
///
/// G24: a call with neither takes what the budget events owe ([crate::budget::take_due]) and ends
/// with a WAKE tail whose slot is an EVENT (the stub sets the duplicate) or a CLOSE (the stub closes
/// it). A call that cannot tail puts it back.
///
/// D9N W3a: a call that queued FREE entries in a device's teardown queue ([crate::d9arena]) and has
/// no kick ends with a WAKE tail whose slot is a TEARDOWN (value = the device's d9 block; the stub
/// VirtualFrees the entries and wakes the lock word when there is one).
pub fn finish<G: Guest>(guest: &G, site: Site, call: &mut NdllCallV2, eax: u32) -> u32 {
    call.eax = eax;
    let th = CallTls::of(call);
    clear_host(th);
    let kick = crate::exec::take_kick(th);
    let word = wake_due(th);
    let teardown = crate::d9arena::take_teardown(kick.is_none());
    let event = if word == 0 && kick.is_none() && teardown.is_none() {
        crate::budget::take_due(th, site.teb32)
    } else {
        None
    };
    if word == 0 && kick.is_none() && event.is_none() && teardown.is_none() {
        return ret_code::RETURN;
    }
    let Some((slot, seq)) = wait_slot(site.teb32) else {
        carry(th, word);
        if let Some(k) = kick {
            k.native();
        }
        if let Some(e) = event {
            crate::budget::put_back(site.teb32, e);
        }
        if let Some(b) = teardown {
            crate::d9arena::put_back_teardown(b);
        }
        return ret_code::RETURN;
    };
    // contract rev 2.3: every method row's aux carries [vmm_w64_wake, 0] (NdllCallV2.aux)
    let wake = u32::try_from(call.aux[0])
        .ok()
        .filter(|&a| a != 0)
        .unwrap_or_else(|| TAILS.get().map_or(0, |t| t.wake));
    let s = match kick {
        Some(k) => {
            let _ = NATIVE_KICK.set(k.native);
            WaitSlot {
                seq,
                kind: slot_kind::KICK,
                word,
                value: u64::from(k.hwnd),
                handle: k.handle,
            }
        }
        None if teardown.is_some() => WaitSlot {
            seq,
            kind: slot_kind::TEARDOWN,
            word,
            value: teardown.map_or(0, u64::from),
            handle: 0,
        },
        None => match event {
            Some(e) => {
                let (kind, h) = match e {
                    crate::budget::Due::Set(h) => (slot_kind::EVENT, h),
                    crate::budget::Due::Close(h) => (slot_kind::CLOSE, h),
                };
                WaitSlot {
                    seq,
                    kind,
                    word: 0,
                    value: u64::from(h),
                    handle: 0,
                }
            }
            None => WaitSlot {
                seq,
                kind: token_kind::LOCK,
                word,
                value: 0,
                handle: 0,
            },
        },
    };
    let w0 = tail::wake_word0(slot, site.via_private, site.id);
    if write_slot(guest, slot, s) && tail(guest, call, wake, w0, eax) == ret_code::TAIL {
        return ret_code::TAIL;
    }
    KICKED[(slot % slab::WAIT_SLOT_COUNT) as usize].store(0, Ordering::Release);
    carry(th, word);
    if let Some(k) = kick {
        k.native();
    }
    if let Some(e) = event {
        crate::budget::put_back(site.teb32, e);
    }
    if let Some(b) = teardown {
        crate::d9arena::put_back_teardown(b);
    }
    ret_code::RETURN
}

/// Rev 2.9: at a call's start, takes the HOST answer meant for it: only on the re-issue of the
/// call that asked (same method, query and token seq). Clears TLS word 0.
pub fn take_host_answer<G: Guest>(th: &CallTls, guest: &G, site: Site, call: &NdllCallV2) {
    th.host_answer.set(None);
    let Some((method, query, seq)) = th.host_asked.take() else {
        return;
    };
    let (Some(t), Ok(teb)) = (TAILS.get(), u32::try_from(call.teb32)) else {
        return;
    };
    if method != site.id {
        return;
    }
    let (Some(a0), Some(a1)) = (
        tls_word(guest, teb, t.tls[0]),
        tls_word(guest, teb, t.tls[1]),
    ) else {
        return;
    };
    if let (Ok(w0), Ok(w1)) = (guest.read_u32(a0), guest.read_u32(a1))
        && w0 == answer::word0(query, method, seq)
        && guest.write_u32(a0, 0).is_ok()
    {
        th.host_answer.set(Some((query, w1)));
    }
}

/// Tests: the current call's HOST answer, as [take_host_answer] would take it.
#[cfg(test)]
pub fn set_host_answer_for_tests(query: u32, value: u32) {
    CallTls::here().host_answer.set(Some((query, value)));
}

/// The current call's answer to query (Some(0): the i686 side's query failed).
pub fn host_answer(query: u32) -> Option<u32> {
    CallTls::here()
        .host_answer
        .get()
        .filter(|a| a.0 == query)
        .map(|a| a.1)
}

fn clear_host(th: &CallTls) {
    th.host_answer.set(None);
}

/// Rev 2.9: the call needs a [vmmate_d3d_w64abi::host_query] only the i686 side can answer (for
/// window hwnd; nothing committed): the wait stub answers it into the TLS words and re-issues.
pub fn tail_host<G: Guest>(
    guest: &G,
    site: Site,
    call: &mut NdllCallV2,
    hwnd: u32,
    query: u32,
) -> u32 {
    let th = CallTls::of(call);
    clear_host(th);
    let token = wait_slot(site.teb32).and_then(|(slot, seq)| {
        let s = WaitSlot {
            seq,
            kind: token_kind::HOST,
            word: u64::from(hwnd),
            value: u64::from(query),
            handle: 0,
        };
        write_slot(guest, slot, s).then(|| {
            th.host_asked.set(Some((site.id, query, seq)));
            Token::new(token_kind::HOST, slot, seq)
        })
    });
    tail_wait(guest, site, call, token)
}

#[cfg(test)]
mod carry_tests {
    /// Every carried wake comes back once, oldest first.
    #[test]
    fn carried_wakes_are_kept_until_woken() {
        let th = super::CallTls::here();
        super::carry(th, 0x10);
        super::carry(th, 0x20);
        super::carry(th, 0x10);
        super::carry(th, 0x30);
        assert_eq!(super::wake_due(th), 0x10);
        assert_eq!(super::wake_due(th), 0x20);
        assert_eq!(super::wake_due(th), 0x30);
        assert_eq!(super::wake_due(th), 0);
    }
}
