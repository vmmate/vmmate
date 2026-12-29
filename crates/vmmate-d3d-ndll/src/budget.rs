//! IDXGIAdapter3's live memory budget on the WoW64 native front (G24): QueryVideoMemoryInfo's
//! budget follows the host's memory pressure through vmmate_d3d12::caps::budget and its usage is
//! what the executor's GPU has allocated, as com.rs answers under VMMATE_D3D12_CAPS=next; and
//! RegisterVideoMemoryBudgetChangeNotificationEvent's events are set when that budget moves.
//!
//! - **Live words.** The GPU process's (pressure, allocated) words in a device's ring (the
//!   recorder's gpu_live, refreshed about once a second) are noted at device creation and at
//!   every Present ([note]), so QueryVideoMemoryInfo reads two atomics and never a device.
//! - **Duplicates.** Native code cannot touch a Wine handle (NdllHost has copy_in, copy_out, bound
//!   and landed only), so Register asks the i686 side (HOST query DUP_EVENT, contract rev 2.10)
//!   for a duplicate of the app's event and registers that, as the COM path does: the app may
//!   close its own handle at once, and a handle value it reuses is never set.
//! - **Signalling.** A budget change queues every registered duplicate; the next call that
//!   returns with no other WAKE work, on any thread, takes one ([take_due]) and ends with a WAKE
//!   tail whose slot is an EVENT: the i686 wake stub calls SetEvent on it.
//! - **Closing.** Unregister, and the final release of the adapter that registered it, drop the
//!   registration and owe the duplicate a CloseHandle, which a later return carries the same way
//!   (a CLOSE slot). It goes out only once no EVENT tail carrying that duplicate can still be in
//!   flight: each such tail is remembered with its thread until that thread's next call starts
//!   ([landed]), by which time its wake stub has run. Only the carrier thread pays for that (a
//!   thread-local flag), and a close still waiting on a carrier is not "due", so no other call
//!   locks for it. A carrier that exits drops its entries with its thread-local flag (by then its
//!   wake stub has run or never will), so the close goes out then. One that stays alive but never
//!   calls into D3D again keeps that duplicate open: nothing proves its wake stub ran, and a
//!   CloseHandle before its SetEvent could set a reused handle value.
//! - **VMMATE_DXGI_BUDGET_LIVE=0**: today's answers (the segment's size, usage 0) and cookie 1
//!   with nothing kept and nothing ever set.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use vmmate_d3d12::caps::{self, BudgetEvents, Mode, Pressure};

use crate::calltls::CallTls;

/// VMMATE_DXGI_BUDGET_LIVE is not 0 (read once).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_switches::DXGI_BUDGET_LIVE.on())
}

/// VMMATE_D3D12_CAPS is next: com.rs's QueryVideoMemoryInfo answers from the host memory only then
/// (caps::Answers::host_memory; read once).
pub fn host_memory() -> bool {
    static NEXT: OnceLock<bool> = OnceLock::new();
    *NEXT.get_or_init(|| {
        Mode::parse_or_next(vmmate_brand::var("VMMATE_D3D12_CAPS").ok().as_deref()) == Mode::Next
    })
}

/// DXGI_QUERY_VIDEO_MEMORY_INFO's words (Budget, CurrentUsage, AvailableForReservation,
/// CurrentReservation) for a segment of size bytes. live: the (pressure, allocated) the local
/// segment answers from (com.rs Adapter_Impl::query_video_memory_info); None, and every non-local
/// segment, answers the size with no usage.
pub fn memory_info(size: u64, live: Option<(Pressure, u64)>) -> [u64; 4] {
    let (budget, usage) = match live {
        Some((p, allocated)) => (caps::budget(size, p), allocated),
        None => (size, 0),
    };
    [budget, usage, budget / 2, 0]
}

/// What a returning call's WAKE tail carries for the budget events (a guest handle, a duplicate
/// this module owns).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    /// SetEvent (slot_kind::EVENT).
    Set(u32),
    /// CloseHandle (slot_kind::CLOSE).
    Close(u32),
}

/// The process's budget state. A test thread has its own (the tests run in parallel and every
/// call's finish consults [take_due]).
struct Global {
    /// The last pressure wire value noted; u32::MAX before the first.
    pressure: AtomicU32,
    allocated: AtomicU64,
    /// queued.len() + the closing duplicates no in-flight EVENT tail carries, so a call's finish
    /// reads one atomic when nothing can go out.
    due: AtomicUsize,
    state: Mutex<State>,
}

struct State {
    /// Registered duplicates by cookie.
    events: BudgetEvents,
    /// (cookie, the adapter's handle) of each registration.
    owners: Vec<(u32, u32)>,
    /// Duplicates a budget change owes a SetEvent, oldest first, each once.
    queued: VecDeque<u32>,
    /// Unregistered duplicates owed a CloseHandle.
    closing: Vec<u32>,
    /// (teb32, duplicate) of each EVENT tail whose thread has not called again since.
    inflight: Vec<(u32, u32)>,
}

const fn global() -> Global {
    Global {
        pressure: AtomicU32::new(u32::MAX),
        allocated: AtomicU64::new(0),
        due: AtomicUsize::new(0),
        state: Mutex::new(State {
            events: BudgetEvents::new(),
            owners: Vec::new(),
            queued: VecDeque::new(),
            closing: Vec::new(),
            inflight: Vec::new(),
        }),
    }
}

#[cfg(not(test))]
static GLOBAL: Global = global();

#[cfg(not(test))]
fn with<R>(f: impl FnOnce(&Global) -> R) -> R {
    f(&GLOBAL)
}

/// [with] from a thread-local destructor (the thread's exit).
#[cfg(not(test))]
fn at_exit(f: impl FnOnce(&Global)) {
    f(&GLOBAL)
}

#[cfg(test)]
thread_local! {
    static GLOBAL: Global = const { global() };
    /// A test's process-wide state, shared by the threads it starts.
    static SHARED: std::cell::Cell<Option<&'static Global>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn with<R>(f: impl FnOnce(&Global) -> R) -> R {
    match SHARED.get() {
        Some(g) => f(g),
        None => GLOBAL.with(f),
    }
}

#[cfg(test)]
fn at_exit(f: impl FnOnce(&Global)) {
    match SHARED.try_with(std::cell::Cell::get).ok().flatten() {
        Some(g) => f(g),
        None => {
            let _ = GLOBAL.try_with(f);
        }
    }
}

/// The teb32 of this thread's EVENT tails still in flight, kept beside CallTls::carried (which
/// [landed] reads, a load) only so that the thread's exit can drop those entries: its wake stubs
/// have run by then, or never will. Touched only when a call carries a SetEvent and when that
/// thread lands.
struct Carrier(std::cell::Cell<u32>);

impl Drop for Carrier {
    fn drop(&mut self) {
        let teb32 = self.0.get();
        if teb32 != 0 {
            at_exit(|g| locked(g, |s| s.inflight.retain(|&(t, _)| t != teb32)));
        }
    }
}

thread_local! {
    static CARRIED: Carrier = const { Carrier(std::cell::Cell::new(0)) };
}

fn closable(s: &State, d: u32) -> bool {
    !s.inflight.iter().any(|&(_, e)| e == d)
}

fn locked<R>(g: &Global, f: impl FnOnce(&mut State) -> R) -> R {
    let mut s = g.state.lock().unwrap_or_else(|e| e.into_inner());
    let r = f(&mut s);
    let ready = s.closing.iter().filter(|&&d| closable(&s, d)).count();
    g.due.store(s.queued.len() + ready, Ordering::Release);
    r
}

/// Notes the live words of r's executor once it sent its hello (before it, they read 0, 0).
pub fn note(r: &crate::recorder::Recorder) {
    if on() && host_memory() && r.gpu_hello().is_some() {
        note_live(r.gpu_live());
    }
}

/// Notes a device's live words (pressure wire value, bytes allocated). A pressure change queues
/// every registered event once. Takes the state lock only on a change, and there reads the newest
/// pressure again, so two racing notes leave the baseline at the last one stored. The budget only
/// moves under VMMATE_D3D12_CAPS=next: nothing is noted otherwise.
pub fn note_live((pressure, allocated): (u32, u64)) {
    if !on() || !host_memory() {
        return;
    }
    with(|g| {
        g.allocated.store(allocated, Ordering::Relaxed);
        if g.pressure.swap(pressure, Ordering::AcqRel) == pressure {
            return;
        }
        locked(g, |s| {
            let now = Pressure::from_wire(g.pressure.load(Ordering::Acquire));
            for e in s.events.observe(now) {
                let e = e as u32;
                if !s.queued.contains(&e) {
                    s.queued.push_back(e);
                }
            }
        });
    });
}

/// The last noted (pressure, allocated): (Normal, 0) before any device.
pub fn live() -> (Pressure, u64) {
    with(|g| match g.pressure.load(Ordering::Acquire) {
        u32::MAX => (Pressure::Normal, 0),
        p => (Pressure::from_wire(p), g.allocated.load(Ordering::Relaxed)),
    })
}

/// Owes dup (a duplicate Register took but did not register) its CloseHandle.
pub fn close_later(dup: u32) {
    with(|g| locked(g, |s| s.closing.push(dup)));
}

/// Registers dup (the i686 side's duplicate of the app's event) for adapter: its cookie. None when
/// the registry is full; the duplicate is then owed its CloseHandle.
pub fn register(adapter: u32, dup: u32) -> Option<u32> {
    with(|g| {
        locked(g, |s| match s.events.register(u64::from(dup)) {
            Some(c) => {
                s.owners.push((c, adapter));
                Some(c)
            }
            None => {
                s.closing.push(dup);
                None
            }
        })
    })
}

fn drop_cookie(s: &mut State, cookie: u32) {
    s.owners.retain(|&(c, _)| c != cookie);
    if let Some(e) = s.events.unregister(cookie) {
        let e = e as u32;
        s.queued.retain(|&q| q != e);
        s.closing.push(e);
    }
}

/// Removes cookie's registration: any SetEvent still queued for its duplicate goes, and the
/// duplicate is owed its CloseHandle.
pub fn unregister(cookie: u32) {
    with(|g| locked(g, |s| drop_cookie(s, cookie)));
}

/// The adapter's final release: its registrations go, as [unregister]s.
pub fn drop_owner(adapter: u32) {
    with(|g| {
        locked(g, |s| {
            let cookies: Vec<u32> = s
                .owners
                .iter()
                .filter(|&&(_, a)| a == adapter)
                .map(|&(c, _)| c)
                .collect();
            for c in cookies {
                drop_cookie(s, c);
            }
        })
    });
}

/// What the returning call of thread teb32 (the calling thread) carries: a queued SetEvent first
/// (remembered as in flight for this thread; never for teb32 0, which [landed] cannot clear, nor
/// once the thread's flag is gone at its exit), else a CloseHandle no in-flight EVENT tail still
/// needs. One relaxed load when nothing can go out.
pub fn take_due(th: &CallTls, teb32: u32) -> Option<Due> {
    with(|g| {
        if g.due.load(Ordering::Relaxed) == 0 {
            return None;
        }
        locked(g, |s| {
            if teb32 != 0
                && !s.queued.is_empty()
                && CARRIED.try_with(|c| c.0.set(teb32)).is_ok()
                && let Some(e) = s.queued.pop_front()
            {
                th.carried.set(teb32);
                s.inflight.push((teb32, e));
                return Some(Due::Set(e));
            }
            let i = s.closing.iter().position(|&d| closable(s, d))?;
            Some(Due::Close(s.closing.swap_remove(i)))
        })
    })
}

/// Puts back what [take_due] gave thread teb32's call that could not tail (no slot, a TLS fault):
/// a SetEvent only while its duplicate is still registered.
pub fn put_back(teb32: u32, due: Due) {
    with(|g| {
        locked(g, |s| match due {
            Due::Set(e) => {
                if let Some(i) = s.inflight.iter().position(|&x| x == (teb32, e)) {
                    s.inflight.swap_remove(i);
                }
                if s.events.contains(u64::from(e)) && !s.queued.contains(&e) {
                    s.queued.push_front(e);
                }
            }
            Due::Close(d) => s.closing.push(d),
        })
    });
}

/// A call of thread teb32 (the calling thread) starts: the wake stubs of its earlier EVENT tails
/// have run. One load of the thread's CallTls unless this thread carried one.
pub fn landed(th: &CallTls, teb32: u32) {
    if teb32 == 0 || th.carried.get() != teb32 {
        return;
    }
    th.carried.set(0);
    let _ = CARRIED.try_with(|c| c.0.set(0));
    with(|g| locked(g, |s| s.inflight.retain(|&(t, _)| t != teb32)));
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    const T1: u32 = 0x10_0000;
    const T2: u32 = 0x20_0000;

    #[test]
    fn memory_info_follows_fake_pressure() {
        assert_eq!(memory_info(8 * GIB, None), [8 * GIB, 0, 4 * GIB, 0]);
        assert_eq!(
            memory_info(8 * GIB, Some((Pressure::Normal, 3 * GIB))),
            [8 * GIB, 3 * GIB, 4 * GIB, 0]
        );
        assert_eq!(
            memory_info(8 * GIB, Some((Pressure::Warn, 3 * GIB))),
            [4 * GIB, 3 * GIB, 2 * GIB, 0]
        );
        assert_eq!(
            memory_info(8 * GIB, Some((Pressure::Critical, 3 * GIB))),
            [2 * GIB, 3 * GIB, GIB, 0]
        );
    }

    #[test]
    fn live_words_before_and_after_a_device() {
        assert_eq!(live(), (Pressure::Normal, 0));
        note_live((1, 5 * GIB));
        assert_eq!(live(), (Pressure::Warn, 5 * GIB));
        note_live((1, 6 * GIB));
        assert_eq!(live(), (Pressure::Warn, 6 * GIB));
    }

    /// A pressure change queues each registered duplicate once; unregistering drops its queued
    /// SetEvent and owes the duplicate a CloseHandle; a put-back goes first, but only while its
    /// duplicate is registered.
    #[test]
    fn register_unregister_and_signal_bookkeeping() {
        note_live((0, 0));
        let a = register(7, 0x40).unwrap();
        let b = register(7, 0x44).unwrap();
        assert_eq!(take_due(CallTls::here(), T1), None);
        note_live((0, 1));
        assert_eq!(take_due(CallTls::here(), T1), None, "no pressure change");
        note_live((1, 1));
        note_live((2, 1));
        assert_eq!(
            take_due(CallTls::here(), T1),
            Some(Due::Set(0x40)),
            "queued once across two changes"
        );
        put_back(T1, Due::Set(0x40));
        unregister(b);
        assert_eq!(take_due(CallTls::here(), T1), Some(Due::Set(0x40)));
        landed(CallTls::here(), T1);
        assert_eq!(
            take_due(CallTls::here(), T1),
            Some(Due::Close(0x44)),
            "0x44's SetEvent left with it"
        );
        assert_eq!(take_due(CallTls::here(), T1), None);
        // a put-back after the Unregister that raced it is dropped
        note_live((0, 1));
        assert_eq!(take_due(CallTls::here(), T2), Some(Due::Set(0x40)));
        unregister(a);
        put_back(T2, Due::Set(0x40));
        assert_eq!(take_due(CallTls::here(), T2), Some(Due::Close(0x40)));
        assert_eq!(take_due(CallTls::here(), T2), None);
        note_live((1, 1));
        assert_eq!(take_due(CallTls::here(), T1), None, "nothing registered");
        unregister(a);
        unregister(0);
    }

    /// A duplicate is closed only once no EVENT tail carrying it can still be in flight.
    #[test]
    fn a_duplicate_closes_after_its_event_tails_landed() {
        note_live((0, 0));
        let a = register(7, 0x50).unwrap();
        note_live((1, 0));
        assert_eq!(take_due(CallTls::here(), T1), Some(Due::Set(0x50)));
        unregister(a);
        assert_eq!(
            take_due(CallTls::here(), T2),
            None,
            "T1's wake stub may not have run yet"
        );
        assert_eq!(
            with(|g| g.due.load(Ordering::Relaxed)),
            0,
            "a close waiting on its carrier is not due: no finish locks for it"
        );
        landed(CallTls::here(), T2);
        assert_eq!(take_due(CallTls::here(), T2), None);
        landed(CallTls::here(), T1);
        assert_eq!(take_due(CallTls::here(), T2), Some(Due::Close(0x50)));
        put_back(T2, Due::Close(0x50));
        assert_eq!(
            take_due(CallTls::here(), T1),
            Some(Due::Close(0x50)),
            "a failed close is retried"
        );
    }

    /// teb32 0 never carries a SetEvent ([landed] could not clear it); a close still goes.
    #[test]
    fn teb_zero_carries_no_set_event() {
        note_live((0, 0));
        register(7, 0x58).unwrap();
        note_live((1, 0));
        assert_eq!(take_due(CallTls::here(), 0), None);
        close_later(0x5c);
        assert_eq!(take_due(CallTls::here(), 0), Some(Due::Close(0x5c)));
        assert_eq!(
            take_due(CallTls::here(), T1),
            Some(Due::Set(0x58)),
            "still queued"
        );
    }

    /// A carrier thread that exits drops its in-flight entry (its wake stub ran or never will), so
    /// the duplicate's close goes out without it calling again.
    #[test]
    fn a_carrier_that_exits_releases_its_close() {
        let g: &'static Global = Box::leak(Box::new(global()));
        SHARED.set(Some(g));
        note_live((0, 0));
        let c = register(7, 0x70).unwrap();
        note_live((1, 0));
        let (took, took_rx) = std::sync::mpsc::channel();
        let (exit, exit_rx) = std::sync::mpsc::channel::<()>();
        let carrier = std::thread::spawn(move || {
            SHARED.set(Some(g));
            took.send(take_due(CallTls::here(), T2)).unwrap();
            exit_rx.recv().unwrap();
        });
        assert_eq!(took_rx.recv().unwrap(), Some(Due::Set(0x70)));
        unregister(c);
        assert_eq!(
            take_due(CallTls::here(), T1),
            None,
            "the carrier lives and has not called again"
        );
        landed(CallTls::here(), T1);
        assert_eq!(
            take_due(CallTls::here(), T1),
            None,
            "another thread's landing changes nothing"
        );
        exit.send(()).unwrap();
        carrier.join().unwrap();
        assert_eq!(take_due(CallTls::here(), T1), Some(Due::Close(0x70)));
        SHARED.set(None);
    }

    /// The adapter's final release drops its registrations only.
    #[test]
    fn an_adapter_release_drops_its_registrations() {
        note_live((0, 0));
        register(7, 0x60).unwrap();
        let other = register(8, 0x64).unwrap();
        drop_owner(7);
        assert_eq!(take_due(CallTls::here(), T1), Some(Due::Close(0x60)));
        note_live((2, 0));
        assert_eq!(take_due(CallTls::here(), T1), Some(Due::Set(0x64)));
        landed(CallTls::here(), T1);
        unregister(other);
        assert_eq!(take_due(CallTls::here(), T1), Some(Due::Close(0x64)));
        drop_owner(9);
        assert_eq!(take_due(CallTls::here(), T1), None);
        close_later(0x68);
        assert_eq!(take_due(CallTls::here(), T1), Some(Due::Close(0x68)));
    }
}
