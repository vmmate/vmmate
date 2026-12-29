// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-xinput/LICENSE)
//! vmmate's XInput modules (docs/designs/wine-exit.md §6 rank 10): xinput1_1, 1_2,
//! 1_3, 1_4 and 9_1_0 from one crate (build.rs: `cfg(xinput_module)` picks the export list).
//!
//! Source of the pads: the pad table (protocol: crates/vmmate-padtable, LGPL) that `vmmate-pads`
//! keeps current from GameController.framework: `C:\windows\vmmate\input\pads.bin` mapped
//! read-only (games cannot corrupt it) and `rumble.bin` read-write. A poll is a seqlock read of a
//! few shared words: no lock, no system call, no HID reports, no thread in the game.
//!
//! Switches (read once per process):
//! | variable | effect |
//! |---|---|
//! | `VMMATE_INPUT=1` | serve XInput in Rust (otherwise every call goes to Wine's module) |
//! | `VMMATE_INPUT_FAKE=N` | with `VMMATE_INPUT=1`: N (0-4) fixed in-process fake pads instead of the table (tests) |
//! | `VMMATE_<M>_WINE=a,b` / `VMMATE_MODSTATS` | vmmate-modrt's kill switches and counters |
//!
//! Without the table (no service, or its heartbeat older than 3 s) every call declines to
//! Wine's module (`<m>_wine.dll`, winebus/HID), so the switch is safe to set anywhere. A table
//! that goes away (closed, or a dead service's stale heartbeat) is dropped and looked for again
//! at most once a second, so a restarted service is picked up.
//!
//! Another program in the prefix cannot make a game fault on the table: a file is mapped only at
//! full size, and Wine refuses to shrink a file any process maps (STATUS_USER_MAPPED_FILE). It
//! can replace `pads.bin` (or make it writable); the service then puts a fresh file in its place
//! within half a second (crates/vmmate-input host.rs), and a game re-checks at most once a second
//! (with the heartbeat check) that the file it maps is still the one at the path, so it moves to
//! the service's file instead of reading a planted or abandoned one.

use core::ffi::c_void;

pub mod xi;

macro_rules! xinput_exports {
    ($name:literal; $($f:ident),* $(,)?) => {
        xinput_exports!(@go $name; [] $($f)*);
    };
    (@go $name:literal; [$($done:tt)*] XInputGetState $($rest:ident)*) => {
        xinput_exports!(@go $name; [$($done)* fn XInputGetState(index: u32, state: *mut c_void) -> u32 => imp::get_state;] $($rest)*);
    };
    (@go $name:literal; [$($done:tt)*] XInputGetStateEx $($rest:ident)*) => {
        xinput_exports!(@go $name; [$($done)* fn XInputGetStateEx(index: u32, state: *mut c_void) -> u32 => imp::get_state_ex;] $($rest)*);
    };
    (@go $name:literal; [$($done:tt)*] XInputSetState $($rest:ident)*) => {
        xinput_exports!(@go $name; [$($done)* fn XInputSetState(index: u32, vibration: *mut c_void) -> u32 => imp::set_state;] $($rest)*);
    };
    (@go $name:literal; [$($done:tt)*] XInputEnable $($rest:ident)*) => {
        xinput_exports!(@go $name; [$($done)* fn XInputEnable(enable: i32) -> () => imp::enable;] $($rest)*);
    };
    (@go $name:literal; [$($done:tt)*] XInputGetCapabilities $($rest:ident)*) => {
        xinput_exports!(@go $name; [$($done)* fn XInputGetCapabilities(index: u32, flags: u32, caps: *mut c_void) -> u32 => imp::capabilities;] $($rest)*);
    };
    (@go $name:literal; [$($done:tt)*] XInputGetCapabilitiesEx $($rest:ident)*) => {
        xinput_exports!(@go $name; [$($done)* fn XInputGetCapabilitiesEx(unk: u32, index: u32, flags: u32, caps: *mut c_void) -> u32 => imp::capabilities_ex;] $($rest)*);
    };
    (@go $name:literal; [$($done:tt)*] XInputGetBatteryInformation $($rest:ident)*) => {
        xinput_exports!(@go $name; [$($done)* fn XInputGetBatteryInformation(index: u32, devtype: u8, battery: *mut c_void) -> u32 => imp::battery;] $($rest)*);
    };
    (@go $name:literal; [$($done:tt)*] XInputGetKeystroke $($rest:ident)*) => {
        xinput_exports!(@go $name; [$($done)* fn XInputGetKeystroke(index: u32, reserved: u32, keystroke: *mut c_void) -> u32 => imp::keystroke;] $($rest)*);
    };
    (@go $name:literal; [$($done:tt)*] XInputGetDSoundAudioDeviceGuids $($rest:ident)*) => {
        xinput_exports!(@go $name; [$($done)* fn XInputGetDSoundAudioDeviceGuids(index: u32, render: *mut c_void, capture: *mut c_void) -> u32 => imp::dsound_guids;] $($rest)*);
    };
    (@go $name:literal; [$($done:tt)*]) => {
        vmmate_modrt::exports! {
            module XINPUT = $name;
            $($done)*
        }
    };
}

// each module's list is the subset of Wine's spec file this crate serves
#[cfg(xinput_module = "xinput1_1")]
xinput_exports!("xinput1_1"; XInputEnable, XInputGetCapabilities, XInputGetDSoundAudioDeviceGuids,
    XInputSetState, XInputGetState);
#[cfg(xinput_module = "xinput1_2")]
xinput_exports!("xinput1_2"; XInputEnable, XInputGetCapabilities, XInputGetDSoundAudioDeviceGuids,
    XInputSetState, XInputGetState);
#[cfg(xinput_module = "xinput1_3")]
xinput_exports!("xinput1_3"; XInputGetState, XInputSetState, XInputGetCapabilities, XInputEnable,
    XInputGetDSoundAudioDeviceGuids, XInputGetBatteryInformation, XInputGetKeystroke, XInputGetStateEx);
#[cfg(xinput_module = "xinput1_4")]
xinput_exports!("xinput1_4"; XInputGetState, XInputSetState, XInputGetCapabilities, XInputEnable,
    XInputGetBatteryInformation, XInputGetKeystroke, XInputGetStateEx, XInputGetCapabilitiesEx);
#[cfg(xinput_module = "xinput9_1_0")]
xinput_exports!("xinput9_1_0"; XInputGetCapabilities, XInputGetDSoundAudioDeviceGuids, XInputSetState,
    XInputGetState);

/// The table views of this process: at most [`views::SLOTS`] mappings, a superseded one unmapped
/// once no call reads it (a per-view count of the calls inside it), so a program that makes the
/// service renew its files again and again cannot make a game leak a view per renewal.
pub mod views {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use vmmate_padtable::Table;

    /// Views a process keeps at most (one published, the rest retired and still read by a call).
    pub const SLOTS: usize = 8;

    struct Slot {
        state: AtomicPtr<u8>,
        rumble: AtomicPtr<u8>,
        id: AtomicU64,
        /// Calls inside this view now.
        users: AtomicU32,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Use {
        Free,
        Published,
        Retired,
    }

    pub struct Views {
        slots: [Slot; SLOTS],
        /// 1 + the published slot; 0: none.
        current: AtomicUsize,
        /// Each slot's use, changed only under this lock (publish and retire: rare).
        uses: Mutex<[Use; SLOTS]>,
    }

    /// A view held by one call (the view is not unmapped before this drops); a [`Table`].
    pub struct Held<'a> {
        t: Table,
        users: Option<&'a AtomicU32>,
        slot: usize,
        id: u64,
    }

    impl Held<'_> {
        /// A table that is never unmapped (in-process fake pads).
        #[must_use]
        pub fn fixed(t: Table) -> Self {
            Self {
                t,
                users: None,
                slot: usize::MAX,
                id: 0,
            }
        }

        /// The identity of the view's state file.
        #[must_use]
        pub fn id(&self) -> u64 {
            self.id
        }
    }

    impl core::ops::Deref for Held<'_> {
        type Target = Table;
        fn deref(&self) -> &Table {
            &self.t
        }
    }

    impl Drop for Held<'_> {
        fn drop(&mut self) {
            if let Some(u) = self.users {
                u.fetch_sub(1, Ordering::Release);
            }
        }
    }

    impl Default for Views {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Views {
        #[must_use]
        pub const fn new() -> Self {
            Self {
                slots: [const {
                    Slot {
                        state: AtomicPtr::new(core::ptr::null_mut()),
                        rumble: AtomicPtr::new(core::ptr::null_mut()),
                        id: AtomicU64::new(0),
                        users: AtomicU32::new(0),
                    }
                }; SLOTS],
                current: AtomicUsize::new(0),
                uses: Mutex::new([Use::Free; SLOTS]),
            }
        }

        /// The published view, held for one call; None when there is none (or it was just
        /// replaced: the caller looks again later).
        #[inline]
        pub fn acquire(&self) -> Option<Held<'_>> {
            let c = self.current.load(Ordering::SeqCst);
            if c == 0 {
                return None;
            }
            let s = &self.slots[c - 1];
            s.users.fetch_add(1, Ordering::SeqCst);
            // still published after the count went up: a retire after this point sees the
            // count (SeqCst), so the view stays mapped until the Held drops; if the slot was
            // reused meanwhile, its new view is the published one and is read below
            if self.current.load(Ordering::SeqCst) != c {
                s.users.fetch_sub(1, Ordering::Release);
                return None;
            }
            // SAFETY: the published slot's views, written before it was published and mapped
            // while the count is up (publish unmaps only retired slots nobody reads).
            let t = unsafe {
                Table::from_ptrs(
                    s.state.load(Ordering::Acquire),
                    s.rumble.load(Ordering::Acquire),
                )
            };
            Some(Held {
                t,
                users: Some(&s.users),
                slot: c - 1,
                id: s.id.load(Ordering::Acquire),
            })
        }

        /// Stops publishing `h`'s view (closed, its service gone, or its file replaced); it is
        /// unmapped by a later [`Views::publish`] once no call reads it.
        ///
        /// `h` is held until the compare-and-swap is done: its count keeps the slot from being
        /// unmapped and reused, so `current == slot + 1` can only name `h`'s own view. (Dropping
        /// it first let a concurrent retire + publish unmap the slot and publish a new view in
        /// it, which this retire then withdrew.)
        pub fn retire(&self, h: Held<'_>) {
            let slot = h.slot;
            if slot >= SLOTS {
                return;
            }
            #[cfg(test)]
            tests::RETIRE_PAUSE.with(|f| {
                if let Some(f) = f.take() {
                    f(self);
                }
            });
            {
                let mut uses = self
                    .uses
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if self
                    .current
                    .compare_exchange(slot + 1, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    uses[slot] = Use::Retired;
                }
            }
            drop(h);
        }

        /// Publishes a freshly mapped table (`id`: its state file's identity). First unmaps (with
        /// `unmap`) every retired view no call reads. False when another view is published
        /// already or every slot is still in use: the caller unmaps `t`.
        pub fn publish(&self, t: Table, id: u64, unmap: impl Fn(Table)) -> bool {
            let mut uses = self
                .uses
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (i, s) in self.slots.iter().enumerate() {
                if uses[i] == Use::Retired && s.users.load(Ordering::SeqCst) == 0 {
                    // SAFETY: the pointers this slot was published with.
                    unmap(unsafe {
                        Table::from_ptrs(
                            s.state.load(Ordering::Relaxed),
                            s.rumble.load(Ordering::Relaxed),
                        )
                    });
                    uses[i] = Use::Free;
                }
            }
            if self.current.load(Ordering::SeqCst) != 0 {
                return false;
            }
            let Some(i) = uses.iter().position(|u| *u == Use::Free) else {
                return false;
            };
            let s = &self.slots[i];
            s.state.store(t.state_ptr().cast_mut(), Ordering::Release);
            s.rumble.store(t.rumble_ptr(), Ordering::Release);
            s.id.store(id, Ordering::Release);
            uses[i] = Use::Published;
            self.current.store(i + 1, Ordering::SeqCst);
            true
        }

        /// Views mapped now (published or retired), for tests.
        #[must_use]
        pub fn mapped(&self) -> usize {
            let uses = self
                .uses
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            uses.iter().filter(|u| **u != Use::Free).count()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Barrier};
        use vmmate_padtable::HeapTable;

        type Pause = Box<dyn FnOnce(&Views)>;
        thread_local! {
            /// Runs once inside this thread's next [`Views::retire`], before its
            /// compare-and-swap (the race window, deterministically).
            pub(super) static RETIRE_PAUSE: core::cell::Cell<Option<Pause>> =
                const { core::cell::Cell::new(None) };
        }

        /// A stale retire (its view retired by another call meanwhile) must not withdraw the
        /// view published after it: while it runs, its own count keeps its slot from reuse.
        #[test]
        fn stale_retire_never_withdraws_a_newer_view() {
            let v: &'static Views = Box::leak(Box::new(Views::new()));
            assert!(v.publish(map(), 1, unmap));
            let a = v.acquire().unwrap();
            let b = v.acquire().unwrap();
            // inside a's retire: b retires the same view and a renewal publishes a new one
            RETIRE_PAUSE.with(|f| {
                f.set(Some(Box::new(move |v: &Views| {
                    v.retire(b);
                    assert!(v.publish(map(), 2, unmap));
                })))
            });
            v.retire(a);
            let h = v.acquire().expect("the newer view stays published");
            assert_eq!(h.id(), 2);
            assert_ne!(h.slot, 0, "slot 0 was still read by the retiring call");
        }

        /// A "mapped" heap table; unmapping it closes it (a reader holding it would see that).
        fn map() -> Table {
            let h: &'static HeapTable = Box::leak(Box::new(HeapTable::new()));
            let t = h.table();
            t.init(1, 0);
            t
        }

        fn unmap(t: Table) {
            assert!(t.open(), "unmapped twice");
            t.close();
        }

        #[test]
        fn superseded_views_are_unmapped_once_unread() {
            let v = Views::new();
            assert!(v.acquire().is_none());
            assert!(v.publish(map(), 1, unmap));
            assert!(!v.publish(map(), 2, |_| ()), "one published at a time");
            let held = v.acquire().unwrap();
            assert_eq!(held.id(), 1);
            let old = *held;
            let reader = v.acquire().unwrap();
            v.retire(held);
            assert!(v.acquire().is_none(), "retired: not handed out");
            assert!(v.publish(map(), 2, unmap));
            assert!(old.open(), "still read by a call: kept mapped");
            assert_eq!(v.mapped(), 2);
            drop(reader);
            let h2 = v.acquire().unwrap();
            assert_eq!(h2.id(), 2);
            v.retire(h2);
            assert!(v.publish(map(), 3, unmap));
            assert!(!old.open(), "unmapped once nobody read it");
            assert_eq!(v.mapped(), 1);
        }

        /// A service renewed in a loop: the views stay bounded.
        #[test]
        fn forced_renewals_do_not_leak() {
            let v = Views::new();
            for i in 0..1000 {
                assert!(v.publish(map(), i, unmap));
                let h = v.acquire().unwrap();
                v.retire(h);
                assert!(v.mapped() <= 1);
            }
            // a call stuck in each view: at most SLOTS views, then publish declines
            let mut stuck = Vec::new();
            for i in 0..2 * SLOTS as u64 {
                if v.publish(map(), i, unmap) {
                    let h = v.acquire().unwrap();
                    stuck.push(v.acquire().unwrap());
                    v.retire(h);
                }
                assert!(v.mapped() <= SLOTS);
            }
            assert_eq!(stuck.len(), SLOTS);
            drop(stuck);
            assert!(v.publish(map(), 99, unmap));
            assert_eq!(v.mapped(), 1);
        }

        /// Readers on other threads never see a view unmapped while they hold it.
        ///
        /// The renewals start once every reader runs (a barrier) and go on past 5000 until each
        /// reader has held a view (bounded at 10 s): on a 2-CPU machine 5000 renewals finish
        /// within one time slice, before some reader is first scheduled (4 of 4 failed),
        /// so past 5000 the publisher yields while its view is published.
        #[test]
        fn concurrent_readers_and_renewals() {
            const READERS: usize = 3;
            let v: &'static Views = Box::leak(Box::new(Views::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let seen = Arc::new(AtomicUsize::new(0));
            let start = Arc::new(Barrier::new(READERS + 1));
            let readers: Vec<_> = (0..READERS)
                .map(|_| {
                    let (stop, seen, start) = (stop.clone(), seen.clone(), start.clone());
                    std::thread::spawn(move || {
                        let mut n = 0u64;
                        start.wait();
                        while !stop.load(Ordering::Relaxed) {
                            if let Some(h) = v.acquire() {
                                for _ in 0..10 {
                                    assert!(h.open(), "a held view was unmapped");
                                }
                                if n == 0 {
                                    seen.fetch_add(1, Ordering::Relaxed);
                                }
                                n += 1;
                            }
                        }
                        n
                    })
                })
                .collect();
            start.wait();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let mut i = 0;
            while i < 5_000
                || (seen.load(Ordering::Relaxed) < READERS && std::time::Instant::now() < deadline)
            {
                v.publish(map(), i, unmap);
                if i >= 5_000 {
                    // the readers run while this view is published
                    std::thread::yield_now();
                }
                if let Some(h) = v.acquire() {
                    v.retire(h);
                }
                i += 1;
            }
            stop.store(true, Ordering::Relaxed);
            for r in readers {
                assert!(r.join().unwrap() > 0);
            }
            assert!(v.mapped() <= SLOTS);
        }
    }
}

/// Where the pads come from in this process.
mod source {
    use super::views::{Held, Views};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use vmmate_padtable::{
        F_CONNECTED, F_FFB, Gamepad, HeapTable, Pad, SlotWriter, battery, button,
    };

    enum Mode {
        Off,
        Fake(HeapTable),
        Shared,
    }

    fn mode() -> &'static Mode {
        static M: OnceLock<Mode> = OnceLock::new();
        M.get_or_init(|| {
            let var = |n: &str| std::env::var(n).ok();
            if var("VMMATE_INPUT").as_deref() != Some("1") {
                return Mode::Off;
            }
            match var("VMMATE_INPUT_FAKE").and_then(|v| v.parse::<usize>().ok()) {
                Some(n) => Mode::Fake(fake(n.min(vmmate_padtable::SLOTS))),
                None => Mode::Shared,
            }
        })
    }

    /// N connected pads with fixed inputs (pad i: A and guide held, left stick at
    /// (1000 (i + 1), -1000), triggers 10 / 200, rumble-capable, wired).
    fn fake(n: usize) -> HeapTable {
        let h = HeapTable::new();
        let t = h.table();
        t.init(0, 0);
        let mut w = SlotWriter::default();
        for i in 0..n {
            w.update(
                &t,
                i,
                Pad {
                    flags: F_CONNECTED | F_FFB,
                    gamepad: Gamepad {
                        buttons: button::A | button::GUIDE,
                        left_trigger: 10,
                        right_trigger: 200,
                        thumb_lx: 1000 * (i as i16 + 1),
                        thumb_ly: -1000,
                        ..Gamepad::default()
                    },
                    vendor: vmmate_padtable::XBOX360_VID,
                    product: vmmate_padtable::XBOX360_PID,
                    battery_type: battery::TYPE_WIRED,
                    battery_level: battery::LEVEL_FULL,
                    caps_buttons: button::ALL,
                    ..Pad::default()
                },
            );
        }
        h
    }

    /// The mapped tables (one published; superseded ones unmapped once no call reads them).
    static VIEWS: Views = Views::new();
    /// Unix seconds before which no new attempt to open the table is made.
    static NEXT_OPEN: AtomicU64 = AtomicU64::new(0);
    /// Unix seconds before which the view's file is not compared with the one at the path again.
    static NEXT_ID_CHECK: AtomicU32 = AtomicU32::new(0);
    static CALLS: AtomicU32 = AtomicU32::new(0);
    /// Every this many calls: the rumble refresh (keeps this process's motor requests alive).
    const REFRESH_EVERY: u32 = 16;
    /// Every this many calls: the service's heartbeat (a service that died without closing).
    const LIVE_EVERY: u32 = 64;

    /// The table this call reads (held until the call ends), or None: the call goes to Wine's
    /// module.
    pub fn table() -> Option<Held<'static>> {
        match mode() {
            Mode::Off => None,
            Mode::Fake(h) => Some(Held::fixed(h.table())),
            Mode::Shared => {
                if let Some(t) = VIEWS.acquire() {
                    if t.open() {
                        // relaxed load and store, not a read-modify-write: a lost count only
                        // moves the checks
                        let n = CALLS.load(Ordering::Relaxed);
                        CALLS.store(n.wrapping_add(1), Ordering::Relaxed);
                        if n.is_multiple_of(REFRESH_EVERY) {
                            t.refresh_rumble(super::sys::pid());
                        }
                        if !n.is_multiple_of(LIVE_EVERY) {
                            return Some(t);
                        }
                        let now = super::sys::now_secs();
                        if t.live(now) && current(t.id(), now) {
                            return Some(t);
                        }
                    }
                    // closed, the service died, or the file was replaced: retire the view
                    // (unmapped once no call reads it); the files at the path now are looked
                    // for below
                    VIEWS.retire(t);
                }
                open()
            }
        }
    }

    /// Whether the state file at the path is still the one mapped (`id`); asked at most once a
    /// second (one open and close of the file), answering yes in between.
    fn current(id: u64, now: u32) -> bool {
        if now < NEXT_ID_CHECK.load(Ordering::Relaxed) {
            return true;
        }
        NEXT_ID_CHECK.store(now.wrapping_add(1), Ordering::Relaxed);
        super::sys::state_id() == Some(id)
    }

    /// Maps the table files, at most once a second; publishes the view if the service is live.
    #[cold]
    fn open() -> Option<Held<'static>> {
        let now = super::sys::now_secs();
        if u64::from(now) < NEXT_OPEN.load(Ordering::Relaxed) {
            return None;
        }
        NEXT_OPEN.store(u64::from(now) + 1, Ordering::Relaxed);
        let (t, id) = super::sys::map_table()?;
        if !t.live(now) {
            // a stale file a killed service left: not published, so unmapped at once
            super::sys::unmap_table(t);
            return None;
        }
        NEXT_ID_CHECK.store(now.wrapping_add(1), Ordering::Relaxed);
        if !VIEWS.publish(t, id, super::sys::unmap_table) {
            // another thread published first (or every slot is still read): never seen by
            // anyone else
            super::sys::unmap_table(t);
        }
        VIEWS.acquire()
    }
}

#[allow(dead_code, reason = "each module exports a subset of these")]
mod imp {
    use super::source::table;
    use super::xi::{self as x, XInput};
    use core::ffi::c_void;

    static XI: XInput = XInput::new();

    unsafe fn put<T: Copy>(p: *mut c_void, v: T) {
        // SAFETY: the caller's out pointer (non-null, checked), unaligned-safe.
        unsafe { p.cast::<T>().write_unaligned(v) };
    }

    unsafe fn state(index: u32, out: *mut c_void, ex: bool) -> Option<u32> {
        let t = table()?;
        if out.is_null() {
            return Some(x::ERROR_BAD_ARGUMENTS);
        }
        Some(match XI.get_state(&t, index, ex) {
            Ok(s) => {
                // SAFETY: XINPUT_STATE out pointer.
                unsafe { put(out, s) };
                x::ERROR_SUCCESS
            }
            Err(e) => e,
        })
    }

    pub unsafe fn get_state(index: u32, out: *mut c_void) -> Option<u32> {
        // SAFETY: the export's contract.
        unsafe { state(index, out, false) }
    }

    pub unsafe fn get_state_ex(index: u32, out: *mut c_void) -> Option<u32> {
        // SAFETY: the export's contract.
        unsafe { state(index, out, true) }
    }

    pub unsafe fn set_state(index: u32, v: *mut c_void) -> Option<u32> {
        let t = table()?;
        XI.set_pid(super::sys::pid());
        if v.is_null() {
            return Some(x::ERROR_BAD_ARGUMENTS);
        }
        // SAFETY: an XINPUT_VIBRATION.
        let v = unsafe { v.cast::<x::Vibration>().read_unaligned() };
        Some(XI.set_state(&t, index, v))
    }

    pub unsafe fn enable(on: i32) -> Option<()> {
        let t = table();
        XI.set_pid(super::sys::pid());
        // remembered even when Wine takes the call (the table may appear later)
        XI.enable(t.as_deref(), on != 0);
        t.map(|_| ())
    }

    pub unsafe fn capabilities(index: u32, flags: u32, out: *mut c_void) -> Option<u32> {
        let t = table()?;
        if out.is_null() {
            return Some(x::ERROR_BAD_ARGUMENTS);
        }
        Some(match XI.capabilities(&t, index, flags) {
            Ok(c) => {
                // SAFETY: XINPUT_CAPABILITIES out pointer.
                unsafe { put(out, c.caps) };
                x::ERROR_SUCCESS
            }
            Err(e) => e,
        })
    }

    pub unsafe fn capabilities_ex(
        _unk: u32,
        index: u32,
        flags: u32,
        out: *mut c_void,
    ) -> Option<u32> {
        let t = table()?;
        if out.is_null() {
            return Some(x::ERROR_BAD_ARGUMENTS);
        }
        Some(match XI.capabilities(&t, index, flags) {
            Ok(c) => {
                // SAFETY: XINPUT_CAPABILITIES_EX out pointer.
                unsafe { put(out, c) };
                x::ERROR_SUCCESS
            }
            Err(e) => e,
        })
    }

    pub unsafe fn battery(index: u32, devtype: u8, out: *mut c_void) -> Option<u32> {
        let t = table()?;
        if out.is_null() {
            return Some(x::ERROR_BAD_ARGUMENTS);
        }
        let (e, b) = XI.battery(&t, index, devtype);
        if e != x::ERROR_BAD_ARGUMENTS {
            // SAFETY: XINPUT_BATTERY_INFORMATION out pointer.
            unsafe { put(out, b) };
        }
        Some(e)
    }

    pub unsafe fn keystroke(index: u32, _reserved: u32, out: *mut c_void) -> Option<u32> {
        let t = table()?;
        if out.is_null() {
            return Some(x::ERROR_BAD_ARGUMENTS);
        }
        Some(match XI.keystroke(&t, index) {
            Ok(k) => {
                // SAFETY: XINPUT_KEYSTROKE out pointer.
                unsafe { put(out, k) };
                x::ERROR_SUCCESS
            }
            Err(e) => e,
        })
    }

    pub unsafe fn dsound_guids(
        index: u32,
        render: *mut c_void,
        capture: *mut c_void,
    ) -> Option<u32> {
        let t = table()?;
        if index as usize >= vmmate_padtable::SLOTS || render.is_null() || capture.is_null() {
            return Some(x::ERROR_BAD_ARGUMENTS);
        }
        let e = XI.dsound_guids(&t, index);
        if e == x::ERROR_SUCCESS {
            // SAFETY: two GUID out pointers (16 bytes each): GUID_NULL, no headset.
            unsafe {
                put(render, [0u8; 16]);
                put(capture, [0u8; 16]);
            }
        }
        Some(e)
    }
}

#[cfg(windows)]
mod sys {
    use core::ffi::c_void;
    use vmmate_padtable::{RUMBLE_BYTES, TABLE_BYTES, Table};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetWindowsDirectoryW(buf: *mut u16, len: u32) -> u32;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sa: *mut c_void,
            disposition: u32,
            flags: u32,
            template: *mut c_void,
        ) -> *mut c_void;
        fn CreateFileMappingW(
            file: *mut c_void,
            sa: *mut c_void,
            protect: u32,
            size_high: u32,
            size_low: u32,
            name: *const u16,
        ) -> *mut c_void;
        fn MapViewOfFile(
            map: *mut c_void,
            access: u32,
            off_high: u32,
            off_low: u32,
            len: usize,
        ) -> *mut c_void;
        fn UnmapViewOfFile(base: *const c_void) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
        fn GetSystemTimeAsFileTime(ft: *mut u64);
        fn GetFileSizeEx(file: *mut c_void, size: *mut i64) -> i32;
        fn GetFileInformationByHandle(file: *mut c_void, info: *mut [u32; 13]) -> i32;
        fn GetCurrentProcessId() -> u32;
    }

    /// Unix seconds (the clock the service's heartbeat uses).
    pub fn now_secs() -> u32 {
        let mut ft = 0u64;
        // SAFETY: a FILETIME-sized out value.
        unsafe { GetSystemTimeAsFileTime(&mut ft) };
        (ft / 10_000_000).saturating_sub(11_644_473_600) as u32
    }

    pub fn pid() -> u32 {
        // SAFETY: no arguments.
        unsafe { GetCurrentProcessId() }
    }

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const SHARE_ALL: u32 = 7;
    const OPEN_EXISTING: u32 = 3;

    /// `%windir%\vmmate\input\<name>` opened with `access`; None when absent.
    fn open(name: &str, access: u32) -> Option<*mut c_void> {
        let mut dir = [0u16; 260];
        // SAFETY: a buffer of its stated length.
        let n = unsafe { GetWindowsDirectoryW(dir.as_mut_ptr(), dir.len() as u32) } as usize;
        if n == 0 || n >= dir.len() {
            return None;
        }
        let path: Vec<u16> = dir[..n]
            .iter()
            .copied()
            .chain("\\vmmate\\input\\".encode_utf16())
            .chain(name.encode_utf16())
            .chain([0])
            .collect();
        // SAFETY: a NUL-terminated path.
        let f = unsafe {
            CreateFileW(
                path.as_ptr(),
                access,
                SHARE_ALL,
                core::ptr::null_mut(),
                OPEN_EXISTING,
                0,
                core::ptr::null_mut(),
            )
        };
        (!f.is_null() && f as isize != -1).then_some(f)
    }

    /// The open file's index (Wine: the inode; a replacement in the same directory has another).
    fn id_of(f: *mut c_void) -> Option<u64> {
        // BY_HANDLE_FILE_INFORMATION: nFileIndexHigh and nFileIndexLow are its words 11 and 12
        let mut i = [0u32; 13];
        // SAFETY: an open handle and a buffer of the structure's size.
        if unsafe { GetFileInformationByHandle(f, &mut i) } == 0 {
            return None;
        }
        Some(u64::from(i[11]) << 32 | u64::from(i[12]))
    }

    /// The identity of the state file at the path now (a replaced file has another).
    pub fn state_id() -> Option<u64> {
        let f = open(vmmate_padtable::STATE_NAME, FILE_READ_ATTRIBUTES)?;
        let id = id_of(f);
        // SAFETY: the handle just opened.
        unsafe { CloseHandle(f) };
        id
    }

    /// `%windir%\vmmate\input\<name>` mapped (MAP_SHARED in Wine: the service's writes are
    /// visible at once), read-only or read-write, and the file's identity; None when the service
    /// has not created it or it is shorter than the service makes it (a game maps only a full
    /// file; once mapped, Wine refuses to shrink it).
    fn map(name: &str, write: bool, len: usize) -> Option<(*mut u8, Option<u64>)> {
        const PAGE_READONLY: u32 = 2;
        const PAGE_READWRITE: u32 = 4;
        const FILE_MAP_WRITE: u32 = 2;
        const FILE_MAP_READ: u32 = 4;
        let (access, protect, view) = if write {
            (GENERIC_READ | GENERIC_WRITE, PAGE_READWRITE, FILE_MAP_WRITE)
        } else {
            (GENERIC_READ, PAGE_READONLY, FILE_MAP_READ)
        };
        let f = open(name, access)?;
        // SAFETY: the handle just opened, closed below (the view keeps the mapping).
        unsafe {
            let mut size = 0i64;
            if GetFileSizeEx(f, &mut size) == 0 || size < vmmate_padtable::FILE_BYTES as i64 {
                CloseHandle(f);
                return None;
            }
            let id = id_of(f);
            let m = CreateFileMappingW(f, core::ptr::null_mut(), protect, 0, 0, core::ptr::null());
            CloseHandle(f);
            if m.is_null() {
                return None;
            }
            let v = MapViewOfFile(m, view, 0, 0, len);
            CloseHandle(m);
            (!v.is_null()).then_some((v.cast(), id))
        }
    }

    /// The state file read-only (no game can corrupt what the others read) and the rumble file
    /// read-write, and the state file's identity.
    pub fn map_table() -> Option<(Table, u64)> {
        let (state, id) = map(vmmate_padtable::STATE_NAME, false, TABLE_BYTES)?;
        let rumble = map(vmmate_padtable::RUMBLE_NAME, true, RUMBLE_BYTES);
        let (Some(id), Some((rumble, _))) = (id, rumble) else {
            // SAFETY: the views just mapped, not used.
            unsafe {
                UnmapViewOfFile(state.cast());
                if let Some((r, _)) = rumble {
                    UnmapViewOfFile(r.cast());
                }
            }
            return None;
        };
        // SAFETY: views of TABLE_BYTES (read-only: only the reading methods are used on it in a
        // Windows process) and RUMBLE_BYTES (read-write), aligned, kept until unmap_table.
        Some((unsafe { Table::from_ptrs(state, rumble) }, id))
    }

    /// Unmaps a view no call reads.
    pub fn unmap_table(t: Table) {
        // SAFETY: the two views map_table made.
        unsafe {
            UnmapViewOfFile(t.state_ptr().cast());
            UnmapViewOfFile(t.rumble_ptr().cast_const().cast());
        }
    }
}

#[cfg(not(windows))]
mod sys {
    use vmmate_padtable::Table;

    /// Host builds (tests) have no table file: `VMMATE_INPUT_FAKE` or nothing.
    pub fn map_table() -> Option<(Table, u64)> {
        None
    }

    pub fn state_id() -> Option<u64> {
        None
    }

    pub fn unmap_table(_: Table) {}

    pub fn now_secs() -> u32 {
        0
    }

    pub fn pid() -> u32 {
        std::process::id()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_build_declines_without_input() {
        // host test processes do not set VMMATE_INPUT: every export declines (no Wine copy on
        // the host, so only the implementation is called here)
        let mut s = [0u8; 16];
        // SAFETY: a valid out buffer.
        let r = unsafe { super::imp::get_state(0, s.as_mut_ptr().cast()) };
        assert_eq!(r, None);
    }
}
