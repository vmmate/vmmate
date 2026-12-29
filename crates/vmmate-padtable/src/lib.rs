// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-padtable/LICENSE)
//! The pad table protocol (docs/designs/wine-exit.md §6 rank 10), shared by the
//! host service `vmmate-pads` (crates/vmmate-input: GameController.framework, CoreHaptics) and the
//! Windows input modules (crates/vmmate-xinput). No platform code: layout, seqlock, file names.
//!
//! Two files per environment under `C:\windows\vmmate\input\`, each one 16 KiB host page:
//! - [`STATE_FILE`] (`pads.bin`): the header and [`SLOTS`] pad slots. Only the service writes it;
//!   it is created mode 0444 and Windows processes map it **read-only**, so no game can corrupt
//!   the state other processes read. A reader still never trusts it: [`Table::read`] gives up
//!   after a bounded number of retries (a writer killed mid-update leaves an odd sequence).
//! - [`RUMBLE_FILE`] (`rumble.bin`): one rumble record per slot, written by the Windows side
//!   (motor speeds, the writing process and its heartbeat) and read by the service with `pread`
//!   ([`RumbleRecords`]; it never maps or writes this file), which stops the motors when the
//!   writer's stamp is older than [`RUMBLE_STALE_SECS`] (the game exited or crashed while
//!   rumbling) or in the future ([`rumble_stale`], [`RumbleTracker`]).
//!
//! Little-endian 32-bit words; every word is accessed atomically (the service maps the state file
//! `MAP_SHARED`, Wine maps both files `MAP_SHARED` in each Windows process that opens them).
//!
//! Truncation (a Windows program clearing the read-only attribute and calling SetEndOfFile) cannot
//! fault a game: Wine refuses to shrink a file any process maps (STATUS_USER_MAPPED_FILE, wineserver
//! `set_fd_eof` and the O_TRUNC sharing check), and a game maps a file only after checking its
//! size. The service's own mapping is unknown to Wine, so the service guards itself (host.rs in
//! vmmate-input: a fault handler over its mapping, a check every half second, a fresh file).

use std::sync::atomic::{AtomicU32, Ordering, fence};

/// The state file under `drive_c` (the Windows side opens `C:\windows\vmmate\input\pads.bin`).
pub const STATE_FILE: &str = "windows/vmmate/input/pads.bin";
/// The rumble file under `drive_c`.
pub const RUMBLE_FILE: &str = "windows/vmmate/input/rumble.bin";
/// The directory of both, relative to `drive_c`, one component per entry.
pub const DIR_COMPONENTS: [&str; 3] = ["windows", "vmmate", "input"];
pub const STATE_NAME: &str = "pads.bin";
pub const RUMBLE_NAME: &str = "rumble.bin";
/// Size of each file: one 16 KiB page (the host page size).
pub const FILE_BYTES: usize = 16384;
pub const MAGIC: u32 = u32::from_le_bytes(*b"VMPD");
/// 2: rumble moved to its own file (state read-only for games).
pub const VERSION: u32 = 2;
/// XUSER_MAX_COUNT.
pub const SLOTS: usize = 4;
pub const HEADER_WORDS: usize = 16;
pub const SLOT_WORDS: usize = 16;
pub const TABLE_WORDS: usize = HEADER_WORDS + SLOTS * SLOT_WORDS;
pub const TABLE_BYTES: usize = TABLE_WORDS * 4;
pub const RUMBLE_SLOT_WORDS: usize = 4;
pub const RUMBLE_WORDS: usize = SLOTS * RUMBLE_SLOT_WORDS;
pub const RUMBLE_BYTES: usize = RUMBLE_WORDS * 4;
/// A table whose heartbeat is older than this is treated as absent (the service died).
pub const STALE_SECS: u32 = 3;
/// A rumble request whose writer has not refreshed it for this long is stopped by the service.
pub const RUMBLE_STALE_SECS: u32 = 5;
/// Seqlock read attempts that spin before [`Table::read`] starts yielding.
pub const READ_SPINS: u32 = 1000;
/// Yields after the spins before [`Table::read`] gives up.
pub const READ_YIELDS: u32 = 32;

const _: () = assert!(TABLE_BYTES <= FILE_BYTES && RUMBLE_BYTES <= FILE_BYTES);

// header words
const H_MAGIC: usize = 0;
const H_VERSION: usize = 1;
const H_SLOTS: usize = 2;
const H_SLOT_WORDS: usize = 3;
/// Unix seconds, written by the service at least once per second.
const H_HEARTBEAT: usize = 4;
const H_PID: usize = 5;

// slot words
const S_SEQ: usize = 0;
const S_FLAGS: usize = 1;
const S_PACKET: usize = 2;
const S_BUTTONS_TRIGGERS: usize = 3;
const S_LEFT: usize = 4;
const S_RIGHT: usize = 5;
const S_IDS: usize = 6;
const S_BATTERY_CAPS: usize = 7;

// rumble record words
/// left motor | right motor << 16 (XINPUT_VIBRATION).
const R_SPEEDS: usize = 0;
/// Bumped after each R_SPEEDS write (by the Windows side, or by the service when it stops an
/// orphaned request).
const R_SEQ: usize = 1;
/// The writing process (a Windows process id; informational, and the owner check of refreshes).
const R_PID: usize = 2;
/// The writer's heartbeat: the table's heartbeat value (unix seconds) when it last refreshed.
const R_BEAT: usize = 3;

/// Slot flags.
pub const F_CONNECTED: u32 = 1;
/// The controller can rumble (XINPUT_CAPS_FFB_SUPPORTED).
pub const F_FFB: u32 = 2;
/// XINPUT_CAPS_WIRELESS.
pub const F_WIRELESS: u32 = 4;

/// XINPUT_GAMEPAD button bits.
pub mod button {
    pub const DPAD_UP: u16 = 0x0001;
    pub const DPAD_DOWN: u16 = 0x0002;
    pub const DPAD_LEFT: u16 = 0x0004;
    pub const DPAD_RIGHT: u16 = 0x0008;
    pub const START: u16 = 0x0010;
    pub const BACK: u16 = 0x0020;
    pub const LEFT_THUMB: u16 = 0x0040;
    pub const RIGHT_THUMB: u16 = 0x0080;
    pub const LEFT_SHOULDER: u16 = 0x0100;
    pub const RIGHT_SHOULDER: u16 = 0x0200;
    /// Only XInputGetStateEx reports it.
    pub const GUIDE: u16 = 0x0400;
    pub const A: u16 = 0x1000;
    pub const B: u16 = 0x2000;
    pub const X: u16 = 0x4000;
    pub const Y: u16 = 0x8000;
    /// What an Xbox 360 pad reports in XINPUT_CAPABILITIES.Gamepad.wButtons (no guide).
    pub const ALL: u16 = 0xF3FF;
}

/// XINPUT_BATTERY_INFORMATION's BatteryType / BatteryLevel.
pub mod battery {
    pub const TYPE_DISCONNECTED: u8 = 0;
    pub const TYPE_WIRED: u8 = 1;
    pub const TYPE_ALKALINE: u8 = 2;
    pub const TYPE_NIMH: u8 = 3;
    pub const LEVEL_EMPTY: u8 = 0;
    pub const LEVEL_LOW: u8 = 1;
    pub const LEVEL_MEDIUM: u8 = 2;
    pub const LEVEL_FULL: u8 = 3;
}

/// The ids XInputGetCapabilitiesEx reports: a wired Xbox 360 controller, the pad every XInput
/// game knows (GameController exposes no USB ids; SDL and others key their mappings on these).
pub const XBOX360_VID: u16 = 0x045E;
pub const XBOX360_PID: u16 = 0x028E;

/// XINPUT_GAMEPAD, field for field.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gamepad {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub thumb_lx: i16,
    pub thumb_ly: i16,
    pub thumb_rx: i16,
    pub thumb_ry: i16,
}

/// One slot as read: everything the XInput functions answer from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pad {
    pub flags: u32,
    pub packet: u32,
    pub gamepad: Gamepad,
    pub vendor: u16,
    pub product: u16,
    pub battery_type: u8,
    pub battery_level: u8,
    /// XINPUT_CAPABILITIES.Gamepad.wButtons: the buttons the controller has.
    pub caps_buttons: u16,
}

impl Pad {
    #[must_use]
    pub fn connected(&self) -> bool {
        self.flags & F_CONNECTED != 0
    }
}

/// A view of a pad table: the state words ([`TABLE_BYTES`]) and the rumble words
/// ([`RUMBLE_BYTES`]), in the service's mappings, a Windows process's two file views (the state
/// one read-only), or heap buffers ([`HeapTable`]).
#[derive(Clone, Copy)]
pub struct Table {
    s: *const AtomicU32,
    r: *const AtomicU32,
}

// SAFETY: every access is an atomic operation on the shared words.
unsafe impl Send for Table {}
// SAFETY: as above.
unsafe impl Sync for Table {}

impl Table {
    /// # Safety
    /// `state` and `rumble` are 4-byte aligned, valid for [`TABLE_BYTES`] and [`RUMBLE_BYTES`]
    /// for as long as the view is used, and accessed by others only through atomic operations.
    /// `state` must be writable if a state-writing method ([`Table::init`], [`Table::write`],
    /// [`Table::heartbeat`], [`Table::close`]) is called; `rumble` must be writable.
    #[must_use]
    pub const unsafe fn from_ptrs(state: *const u8, rumble: *mut u8) -> Self {
        Self {
            s: state.cast::<AtomicU32>(),
            r: rumble.cast_const().cast::<AtomicU32>(),
        }
    }

    /// The state view's base (to unmap it).
    #[must_use]
    pub fn state_ptr(&self) -> *const u8 {
        self.s.cast()
    }

    /// The rumble view's base (to unmap it).
    #[must_use]
    pub fn rumble_ptr(&self) -> *mut u8 {
        self.r.cast_mut().cast()
    }

    #[inline]
    fn word(&self, i: usize) -> &AtomicU32 {
        debug_assert!(i < TABLE_WORDS);
        // SAFETY: from_ptrs' contract: TABLE_WORDS valid atomic words.
        unsafe { &*self.s.add(i) }
    }

    #[inline]
    fn slot(&self, slot: usize, i: usize) -> &AtomicU32 {
        self.word(HEADER_WORDS + slot * SLOT_WORDS + i)
    }

    #[inline]
    fn rum(&self, slot: usize, i: usize) -> &AtomicU32 {
        debug_assert!(slot < SLOTS && i < RUMBLE_SLOT_WORDS);
        // SAFETY: from_ptrs' contract: RUMBLE_WORDS valid atomic words.
        unsafe { &*self.r.add(slot * RUMBLE_SLOT_WORDS + i) }
    }

    /// Writes a fresh header (the service, before anything else); every slot disconnected, no
    /// rumble.
    pub fn init(&self, pid: u32, now_secs: u32) {
        for i in 0..TABLE_WORDS {
            self.word(i).store(0, Ordering::Relaxed);
        }
        for s in 0..SLOTS {
            for i in 0..RUMBLE_SLOT_WORDS {
                self.rum(s, i).store(0, Ordering::Relaxed);
            }
        }
        self.word(H_VERSION).store(VERSION, Ordering::Relaxed);
        self.word(H_SLOTS).store(SLOTS as u32, Ordering::Relaxed);
        self.word(H_SLOT_WORDS)
            .store(SLOT_WORDS as u32, Ordering::Relaxed);
        self.word(H_PID).store(pid, Ordering::Relaxed);
        self.word(H_HEARTBEAT).store(now_secs, Ordering::Relaxed);
        // the magic last: a reader sees a complete header or none
        self.word(H_MAGIC).store(MAGIC, Ordering::Release);
    }

    pub fn heartbeat(&self, now_secs: u32) {
        self.word(H_HEARTBEAT).store(now_secs, Ordering::Release);
    }

    /// The service's last heartbeat (unix seconds): the clock the Windows side stamps its rumble
    /// refreshes with (no system call in the game).
    #[must_use]
    pub fn heartbeat_secs(&self) -> u32 {
        self.word(H_HEARTBEAT).load(Ordering::Relaxed)
    }

    /// The service is there: the header is ours and its heartbeat is recent.
    #[must_use]
    pub fn live(&self, now_secs: u32) -> bool {
        self.word(H_MAGIC).load(Ordering::Acquire) == MAGIC
            && self.word(H_VERSION).load(Ordering::Relaxed) == VERSION
            && now_secs.wrapping_sub(self.heartbeat_secs()) <= STALE_SECS
    }

    /// One load: the header is ours and the service has not closed it (the per-call check; the
    /// heartbeat, [`Table::live`], catches a service that died without closing).
    #[inline]
    #[must_use]
    pub fn open(&self) -> bool {
        self.word(H_MAGIC).load(Ordering::Acquire) == MAGIC
    }

    /// The service leaves: readers stop using the table at their next call.
    pub fn close(&self) {
        self.word(H_MAGIC).store(0, Ordering::Release);
    }

    #[must_use]
    pub fn service_pid(&self) -> u32 {
        self.word(H_PID).load(Ordering::Relaxed)
    }

    /// Publishes a slot (single writer: the service). The packet number is the caller's.
    pub fn write(&self, slot: usize, p: &Pad) {
        let seq = self.slot(slot, S_SEQ);
        let s = seq.load(Ordering::Relaxed);
        seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        let words = encode(p);
        for (i, v) in words {
            self.slot(slot, i).store(v, Ordering::Relaxed);
        }
        seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// Reads a slot consistently (seqlock: retries while the service writes it). `None` when no
    /// consistent copy came within [`READ_SPINS`] spins and [`READ_YIELDS`] yields: a writer that
    /// died mid-update (odd sequence for good) or a corrupted table. Callers treat it as no pad.
    #[must_use]
    pub fn read(&self, slot: usize) -> Option<Pad> {
        let seq = self.slot(slot, S_SEQ);
        for attempt in 0..READ_SPINS + READ_YIELDS {
            if attempt >= READ_SPINS {
                std::thread::yield_now();
            } else if attempt > 0 {
                core::hint::spin_loop();
            }
            let s1 = seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                continue;
            }
            let r = |i| self.slot(slot, i).load(Ordering::Relaxed);
            let (flags, packet, bt, l, rr, ids, bc) = (
                r(S_FLAGS),
                r(S_PACKET),
                r(S_BUTTONS_TRIGGERS),
                r(S_LEFT),
                r(S_RIGHT),
                r(S_IDS),
                r(S_BATTERY_CAPS),
            );
            fence(Ordering::Acquire);
            if seq.load(Ordering::Relaxed) != s1 {
                continue;
            }
            let (lx, ly) = unpack(l);
            let (rx, ry) = unpack(rr);
            return Some(Pad {
                flags,
                packet,
                gamepad: Gamepad {
                    buttons: bt as u16,
                    left_trigger: (bt >> 16) as u8,
                    right_trigger: (bt >> 24) as u8,
                    thumb_lx: lx,
                    thumb_ly: ly,
                    thumb_rx: rx,
                    thumb_ry: ry,
                },
                vendor: ids as u16,
                product: (ids >> 16) as u16,
                battery_type: bc as u8,
                battery_level: (bc >> 8) as u8,
                caps_buttons: (bc >> 16) as u16,
            });
        }
        None
    }

    /// The Windows side: the motor speeds an XInputSetState asks for, from process `pid`
    /// (stamped with the service's heartbeat clock).
    pub fn set_rumble(&self, slot: usize, left: u16, right: u16, pid: u32) {
        self.rum(slot, R_PID).store(pid, Ordering::Relaxed);
        self.rum(slot, R_BEAT)
            .store(self.heartbeat_secs(), Ordering::Relaxed);
        self.rum(slot, R_SPEEDS)
            .store(u32::from(left) | u32::from(right) << 16, Ordering::Relaxed);
        self.rum(slot, R_SEQ).fetch_add(1, Ordering::Release);
    }

    /// The Windows side, now and then while it runs: keeps the motors of the slots process `pid`
    /// set running (the service stops a request whose writer stopped refreshing).
    pub fn refresh_rumble(&self, pid: u32) {
        let now = self.heartbeat_secs();
        for s in 0..SLOTS {
            if self.rum(s, R_SPEEDS).load(Ordering::Relaxed) != 0
                && self.rum(s, R_PID).load(Ordering::Relaxed) == pid
                && self.rum(s, R_BEAT).load(Ordering::Relaxed) != now
            {
                self.rum(s, R_BEAT).store(now, Ordering::Relaxed);
            }
        }
    }

    /// `(seq, left, right)` of the slot's request in this view (tests: the service reads
    /// [`RumbleRecords`] from the file).
    #[must_use]
    pub fn rumble(&self, slot: usize) -> (u32, u16, u16) {
        let seq = self.rum(slot, R_SEQ).load(Ordering::Acquire);
        let v = self.rum(slot, R_SPEEDS).load(Ordering::Relaxed);
        (seq, v as u16, (v >> 16) as u16)
    }

    /// The process that set the slot's rumble last in this view (0: none).
    #[must_use]
    pub fn rumble_writer(&self, slot: usize) -> u32 {
        self.rum(slot, R_PID).load(Ordering::Relaxed)
    }

    /// The service, between its own writes (single writer): whether every state word is what it
    /// wrote: the header (`pid`, heartbeat `beat`), every slot equal to what `w` published (an
    /// even sequence) and the unused words zero. Anything else means the file was changed under
    /// the service (made writable and written, or shrunk and grown again: zeros), even when its
    /// inode, size and mode are back as they were. The first difference found, or None.
    #[must_use]
    pub fn verify(&self, w: &SlotWriter, pid: u32, beat: u32) -> Option<&'static str> {
        let h = |i| self.word(i).load(Ordering::Relaxed);
        if h(H_MAGIC) != MAGIC {
            return Some("magic");
        }
        if (h(H_VERSION), h(H_SLOTS), h(H_SLOT_WORDS)) != (VERSION, SLOTS as u32, SLOT_WORDS as u32)
        {
            return Some("header layout");
        }
        if (h(H_PID), h(H_HEARTBEAT)) != (pid, beat) {
            return Some("header pid or heartbeat");
        }
        if (H_PID + 1..HEADER_WORDS).any(|i| h(i) != 0) {
            return Some("unused header words");
        }
        for slot in 0..SLOTS {
            let r = |i| self.slot(slot, i).load(Ordering::Relaxed);
            if r(S_SEQ) & 1 != 0 {
                return Some("odd slot sequence");
            }
            if encode(&w.published(slot)).iter().any(|&(i, v)| r(i) != v) {
                return Some("slot contents");
            }
            if (S_BATTERY_CAPS + 1..SLOT_WORDS).any(|i| r(i) != 0) {
                return Some("unused slot words");
            }
        }
        None
    }

    /// A copy of the rumble words (tests; the service reads the file instead,
    /// [`RumbleRecords::from_bytes`]).
    #[must_use]
    pub fn rumble_records(&self) -> RumbleRecords {
        let mut w = [0u32; RUMBLE_WORDS];
        for (i, v) in w.iter_mut().enumerate() {
            *v = self
                .rum(i / RUMBLE_SLOT_WORDS, i % RUMBLE_SLOT_WORDS)
                .load(Ordering::Acquire);
        }
        RumbleRecords(w)
    }
}

/// Whether a rumble request stamped `beat` is orphaned at `now_secs`: older than
/// [`RUMBLE_STALE_SECS`] (its writer stopped refreshing: the game exited or crashed), or more than
/// a second in the future (the stamp is the service's own heartbeat, which is never ahead of the
/// service's clock, so a future one is forged or corrupt and would otherwise keep the motors on).
#[must_use]
pub fn rumble_stale(beat: u32, now_secs: u32) -> bool {
    let age = now_secs.wrapping_sub(beat) as i32;
    age > RUMBLE_STALE_SECS as i32 || age < -1
}

/// The service's copy of the rumble file: it reads `rumble.bin` with `pread` into this (no
/// mapping a Windows process could truncate under it; a short read leaves the missing words 0).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RumbleRecords(pub [u32; RUMBLE_WORDS]);

impl RumbleRecords {
    /// The records in `bytes` (little-endian words); words past its end read 0.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut w = [0u32; RUMBLE_WORDS];
        for (v, c) in w.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *v = u32::from_le_bytes(*c);
        }
        Self(w)
    }

    fn word(&self, slot: usize, i: usize) -> u32 {
        self.0[slot * RUMBLE_SLOT_WORDS + i]
    }

    /// `(left, right)` motor speeds requested for `slot`.
    #[must_use]
    pub fn speeds(&self, slot: usize) -> (u16, u16) {
        let v = self.word(slot, R_SPEEDS);
        (v as u16, (v >> 16) as u16)
    }

    /// The process that set the slot's rumble last (0: none).
    #[must_use]
    pub fn writer(&self, slot: usize) -> u32 {
        self.word(slot, R_PID)
    }

    /// The writer's last refresh (the table heartbeat value it saw).
    #[must_use]
    pub fn beat(&self, slot: usize) -> u32 {
        self.word(slot, R_BEAT)
    }
}

/// The service's rumble bookkeeping: what each slot's motors should run at. The service never
/// writes the rumble file; an orphaned request ([`rumble_stale`]) is simply not played (it stays
/// in the file until a game writes the slot again).
#[derive(Clone, Copy, Debug, Default)]
pub struct RumbleTracker {
    want: [(u16, u16); SLOTS],
}

impl RumbleTracker {
    /// Takes the records read at `now_secs`; the slots whose wanted speeds changed, as a bit mask
    /// ([`RumbleTracker::want`] has the new speeds).
    pub fn update(&mut self, r: &RumbleRecords, now_secs: u32) -> u32 {
        let mut mask = 0;
        for s in 0..SLOTS {
            let mut v = r.speeds(s);
            if v != (0, 0) && rumble_stale(r.beat(s), now_secs) {
                v = (0, 0);
            }
            if v != self.want[s] {
                self.want[s] = v;
                mask |= 1 << s;
            }
        }
        mask
    }

    /// `(left, right)`: the speeds slot `slot`'s motors should run at.
    #[must_use]
    pub fn want(&self, slot: usize) -> (u16, u16) {
        self.want[slot]
    }
}

/// A pad's slot words (after the sequence), as [`Table::write`] stores them.
fn encode(p: &Pad) -> [(usize, u32); 7] {
    let g = &p.gamepad;
    [
        (S_FLAGS, p.flags),
        (S_PACKET, p.packet),
        (
            S_BUTTONS_TRIGGERS,
            u32::from(g.buttons)
                | u32::from(g.left_trigger) << 16
                | u32::from(g.right_trigger) << 24,
        ),
        (S_LEFT, pack(g.thumb_lx, g.thumb_ly)),
        (S_RIGHT, pack(g.thumb_rx, g.thumb_ry)),
        (S_IDS, u32::from(p.vendor) | u32::from(p.product) << 16),
        (
            S_BATTERY_CAPS,
            u32::from(p.battery_type)
                | u32::from(p.battery_level) << 8
                | u32::from(p.caps_buttons) << 16,
        ),
    ]
}

fn pack(a: i16, b: i16) -> u32 {
    u32::from(a as u16) | u32::from(b as u16) << 16
}

fn unpack(v: u32) -> (i16, i16) {
    (v as u16 as i16, (v >> 16) as u16 as i16)
}

/// A table on the heap (tests, and the Windows modules' in-process fake controllers).
pub struct HeapTable {
    state: Box<[AtomicU32]>,
    rumble: Box<[AtomicU32]>,
}

impl Default for HeapTable {
    fn default() -> Self {
        Self::new()
    }
}

impl HeapTable {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: (0..TABLE_WORDS).map(|_| AtomicU32::new(0)).collect(),
            rumble: (0..RUMBLE_WORDS).map(|_| AtomicU32::new(0)).collect(),
        }
    }

    #[must_use]
    pub fn table(&self) -> Table {
        // SAFETY: TABLE_WORDS and RUMBLE_WORDS aligned atomic words that live as long as self
        // (interior mutability: written only through atomics).
        unsafe {
            Table::from_ptrs(
                self.state.as_ptr().cast(),
                self.rumble.as_ptr().cast_mut().cast(),
            )
        }
    }
}

/// The service's per-slot bookkeeping: assigns packet numbers (bumped when the state changes,
/// as Windows does) and publishes.
#[derive(Default)]
pub struct SlotWriter {
    last: [Option<Pad>; SLOTS],
    packet: [u32; SLOTS],
}

impl SlotWriter {
    /// Publishes `pad` (its packet number ignored) if anything changed.
    pub fn update(&mut self, t: &Table, slot: usize, mut pad: Pad) {
        pad.packet = 0;
        if self.last[slot] == Some(pad) {
            return;
        }
        if self.last[slot].map(|l| l.gamepad) != Some(pad.gamepad) {
            self.packet[slot] = self.packet[slot].wrapping_add(1);
        }
        self.last[slot] = Some(pad);
        pad.packet = self.packet[slot];
        t.write(slot, &pad);
    }

    /// Writes every slot published so far again, packet numbers included: after the service
    /// replaced the table file (host.rs), the fresh table shows what readers saw before.
    pub fn republish(&self, t: &Table) {
        for (slot, last) in self.last.iter().enumerate() {
            if let Some(mut p) = *last {
                p.packet = self.packet[slot];
                t.write(slot, &p);
            }
        }
    }

    /// What the slot shows now (packet included): the last pad published, or no pad.
    #[must_use]
    pub fn published(&self, slot: usize) -> Pad {
        self.last[slot].map_or_else(Pad::default, |p| Pad {
            packet: self.packet[slot],
            ..p
        })
    }

    /// The slot's controller left.
    pub fn disconnect(&mut self, t: &Table, slot: usize) {
        self.update(t, slot, Pad::default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(buttons: u16) -> Pad {
        Pad {
            flags: F_CONNECTED | F_FFB,
            gamepad: Gamepad {
                buttons,
                left_trigger: 7,
                right_trigger: 255,
                thumb_lx: -32768,
                thumb_ly: 32767,
                thumb_rx: -1,
                thumb_ry: 1,
            },
            vendor: XBOX360_VID,
            product: XBOX360_PID,
            battery_type: battery::TYPE_WIRED,
            battery_level: battery::LEVEL_FULL,
            caps_buttons: button::ALL,
            ..Pad::default()
        }
    }

    #[test]
    fn round_trip_and_liveness() {
        let h = HeapTable::new();
        let t = h.table();
        assert!(!t.live(100));
        t.init(42, 100);
        assert!(t.live(100) && t.live(103) && !t.live(104));
        assert_eq!(t.service_pid(), 42);
        assert!(!t.read(0).unwrap().connected());
        let p = Pad {
            packet: 9,
            ..pad(button::A | button::GUIDE)
        };
        t.write(2, &p);
        assert_eq!(t.read(2), Some(p));
        assert_eq!(t.read(1), Some(Pad::default()));
        t.heartbeat(200);
        assert!(t.live(201) && !t.live(100));
    }

    #[test]
    fn packets_count_changes_only() {
        let h = HeapTable::new();
        let t = h.table();
        t.init(1, 0);
        let mut w = SlotWriter::default();
        let rd = |s| t.read(s).unwrap();
        w.update(&t, 0, pad(0));
        assert_eq!(rd(0).packet, 1);
        w.update(&t, 0, pad(0));
        assert_eq!(rd(0).packet, 1, "same state: same packet");
        w.update(&t, 0, pad(button::B));
        assert_eq!(rd(0).packet, 2);
        let mut b = pad(button::B);
        b.battery_level = battery::LEVEL_LOW;
        w.update(&t, 0, b);
        assert_eq!(rd(0).packet, 2, "battery is not input");
        assert_eq!(rd(0).battery_level, battery::LEVEL_LOW);
        w.disconnect(&t, 0);
        assert!(!rd(0).connected());
    }

    /// A writer killed mid-update (or a corrupted page) leaves an odd sequence: the reader
    /// gives up in bounded time instead of spinning forever, and recovers when it is even again.
    #[test]
    fn odd_sequence_is_bounded() {
        let h = HeapTable::new();
        let t = h.table();
        t.init(1, 0);
        t.write(1, &pad(button::A));
        t.slot(1, S_SEQ).fetch_add(1, Ordering::Relaxed);
        let start = std::time::Instant::now();
        assert_eq!(t.read(1), None);
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        assert!(t.read(0).is_some(), "other slots unaffected");
        t.slot(1, S_SEQ).fetch_add(1, Ordering::Relaxed);
        assert_eq!(t.read(1).map(|p| p.gamepad.buttons), Some(button::A));
    }

    #[test]
    fn rumble_channel_and_orphans() {
        let h = HeapTable::new();
        let t = h.table();
        t.init(1, 1000);
        let mut k = RumbleTracker::default();
        assert_eq!(
            k.update(&t.rumble_records(), 1000),
            0,
            "idle: nothing to play"
        );
        let (s0, ..) = t.rumble(3);
        t.set_rumble(3, 65535, 1, 77);
        let (s1, l, r) = t.rumble(3);
        assert_ne!(s0, s1);
        assert_eq!((l, r, t.rumble_writer(3)), (65535, 1, 77));
        let rec = t.rumble_records();
        assert_eq!(
            (rec.speeds(3), rec.writer(3), rec.beat(3)),
            ((65535, 1), 77, 1000)
        );
        assert_eq!(k.update(&rec, 1000), 1 << 3);
        assert_eq!(k.want(3), (65535, 1));
        assert_eq!(k.update(&rec, 1001), 0, "unchanged: not replayed");
        // the writer keeps refreshing: kept
        t.heartbeat(1000 + RUMBLE_STALE_SECS + 3);
        t.refresh_rumble(77);
        assert_eq!(
            k.update(&t.rumble_records(), 1000 + RUMBLE_STALE_SECS + 4),
            0
        );
        // another process's refresh does not keep it alive
        t.heartbeat(1000 + 3 * RUMBLE_STALE_SECS);
        t.refresh_rumble(78);
        assert_eq!(
            k.update(&t.rumble_records(), 1000 + 3 * RUMBLE_STALE_SECS),
            1 << 3
        );
        assert_eq!(k.want(3), (0, 0));
        // the service never writes the request back; a new request from the game plays again
        assert_eq!(t.rumble(3).1, 65535);
        t.set_rumble(3, 5, 6, 77);
        assert_eq!(
            k.update(&t.rumble_records(), 1000 + 3 * RUMBLE_STALE_SECS),
            1 << 3
        );
        assert_eq!(k.want(3), (5, 6));
    }

    /// A stamp more than a second ahead of the service's clock is forged or corrupt: not played
    /// (it would otherwise keep the motors on until the clock caught up).
    #[test]
    fn future_rumble_stamp_is_stale() {
        assert!(!rumble_stale(1000, 1000));
        assert!(!rumble_stale(1001, 1000), "one second of skew is tolerated");
        assert!(rumble_stale(1002, 1000));
        assert!(rumble_stale(u32::MAX, 1000));
        assert!(!rumble_stale(1000, 1000 + RUMBLE_STALE_SECS));
        assert!(rumble_stale(1000, 1001 + RUMBLE_STALE_SECS));
        let mut w = [0u32; RUMBLE_WORDS];
        w[R_SPEEDS] = 0x0001_0001;
        w[R_BEAT] = 5000;
        let mut k = RumbleTracker::default();
        assert_eq!(k.update(&RumbleRecords(w), 1000), 0);
        assert_eq!(k.want(0), (0, 0));
    }

    #[test]
    fn short_rumble_file_reads_zero() {
        let mut b = vec![0u8; RUMBLE_BYTES];
        b[0..4].copy_from_slice(&0x0002_0001u32.to_le_bytes());
        b[12..16].copy_from_slice(&7u32.to_le_bytes());
        let full = RumbleRecords::from_bytes(&b);
        assert_eq!((full.speeds(0), full.beat(0)), ((1, 2), 7));
        assert_eq!(RumbleRecords::from_bytes(&b[..6]).speeds(0), (1, 2));
        assert_eq!(RumbleRecords::from_bytes(&b[..6]).beat(0), 0);
        assert_eq!(RumbleRecords::from_bytes(&[]), RumbleRecords::default());
    }

    /// Any word the service did not write is found, whatever the file's inode, size and mode.
    #[test]
    fn verify_finds_foreign_words() {
        let h = HeapTable::new();
        let t = h.table();
        t.init(9, 100);
        let mut w = SlotWriter::default();
        assert_eq!(t.verify(&w, 9, 100), None);
        w.update(&t, 1, pad(button::A));
        assert_eq!(t.verify(&w, 9, 100), None);
        assert_eq!(t.verify(&w, 8, 100), Some("header pid or heartbeat"));
        assert_eq!(t.verify(&w, 9, 101), Some("header pid or heartbeat"));
        let poke = |i: usize, v: u32| {
            let old = t.word(i).swap(v, Ordering::Relaxed);
            let r = t.verify(&w, 9, 100);
            t.word(i).store(old, Ordering::Relaxed);
            r
        };
        assert_eq!(poke(H_MAGIC, 0), Some("magic"));
        assert_eq!(poke(H_SLOTS, 3), Some("header layout"));
        assert_eq!(poke(HEADER_WORDS - 1, 1), Some("unused header words"));
        let s1 = HEADER_WORDS + SLOT_WORDS;
        assert_eq!(poke(s1 + S_FLAGS, 0), Some("slot contents"), "pad 1 hidden");
        assert_eq!(
            poke(HEADER_WORDS + S_FLAGS, F_CONNECTED),
            Some("slot contents"),
            "fake pad 0"
        );
        assert_eq!(poke(s1 + S_SEQ, 7), Some("odd slot sequence"));
        assert_eq!(poke(s1 + SLOT_WORDS - 1, 1), Some("unused slot words"));
        assert_eq!(t.verify(&w, 9, 100), None);
        // a file shrunk and grown again reads zeros
        for i in 0..TABLE_WORDS {
            t.word(i).store(0, Ordering::Relaxed);
        }
        assert_eq!(t.verify(&w, 9, 100), Some("magic"));
    }

    #[test]
    fn republish_restores_a_fresh_table() {
        let h = HeapTable::new();
        let t = h.table();
        t.init(1, 0);
        let mut w = SlotWriter::default();
        w.update(&t, 1, pad(button::X));
        w.update(&t, 1, pad(button::Y));
        let before = t.read(1);
        let h2 = HeapTable::new();
        let t2 = h2.table();
        t2.init(1, 0);
        w.republish(&t2);
        assert_eq!(t2.read(1), before);
        assert_eq!(t2.read(1).map(|p| p.packet), Some(2));
        assert_eq!(t2.read(0), Some(Pad::default()));
    }

    #[test]
    fn concurrent_reads_are_never_torn() {
        let h = std::sync::Arc::new(HeapTable::new());
        let t = h.table();
        t.init(1, 0);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (h, stop) = (h.clone(), stop.clone());
            std::thread::spawn(move || {
                let t = h.table();
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    // a busy writer may make a read give up (None), never tear it
                    let Some(p) = t.read(0) else { continue };
                    // the writer keeps every field equal to the packet's low bits
                    let v = p.packet as u16;
                    assert_eq!(p.gamepad.buttons, v);
                    assert_eq!(p.gamepad.thumb_lx as u16, v);
                    assert_eq!(p.gamepad.thumb_ry as u16, v);
                    assert_eq!(p.vendor, v);
                    n += 1;
                }
                n
            })
        };
        for i in 0..200_000u32 {
            let v = i as u16;
            let g = Gamepad {
                buttons: v,
                thumb_lx: v as i16,
                thumb_ly: v as i16,
                thumb_rx: v as i16,
                thumb_ry: v as i16,
                ..Gamepad::default()
            };
            t.write(
                0,
                &Pad {
                    flags: F_CONNECTED,
                    packet: i,
                    gamepad: g,
                    vendor: v,
                    ..Pad::default()
                },
            );
        }
        stop.store(true, Ordering::Relaxed);
        assert!(reader.join().unwrap() > 0);
    }
}
