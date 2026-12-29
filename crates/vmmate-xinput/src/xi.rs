// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-xinput/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/xinput1_3/main.c
//   Copyright 2008 Andrew Fenn
//   Copyright 2018 Aric Stewart
//   Copyright 2021 Rémi Bernon for CodeWeavers
//! The XInput functions over a pad table (portable: host tests drive them with a fake
//! controller source, a heap table and its writer). Return codes and argument checks follow
//! Wine's xinput1_3/main.c (the oracle, its tests in dlls/xinput1_3/tests); where Wine stubs
//! what Windows does (battery, audio GUIDs, capability resolution, XInputEnable's neutral
//! state) the Windows behaviour is implemented.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use vmmate_padtable::{F_FFB, F_WIRELESS, Gamepad, Pad, SLOTS, Table, battery, button};

pub const ERROR_SUCCESS: u32 = 0;
pub const ERROR_NOT_SUPPORTED: u32 = 50;
pub const ERROR_BAD_ARGUMENTS: u32 = 160;
pub const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;
pub const ERROR_EMPTY: u32 = 4306;

pub const XUSER_INDEX_ANY: u32 = 0xFF;
pub const XINPUT_FLAG_GAMEPAD: u32 = 1;
pub const XINPUT_DEVTYPE_GAMEPAD: u8 = 1;
pub const XINPUT_DEVSUBTYPE_GAMEPAD: u8 = 1;
pub const XINPUT_CAPS_FFB_SUPPORTED: u16 = 0x0001;
pub const XINPUT_CAPS_WIRELESS: u16 = 0x0002;
pub const BATTERY_DEVTYPE_GAMEPAD: u8 = 0;
pub const BATTERY_DEVTYPE_HEADSET: u8 = 1;
pub const XINPUT_KEYSTROKE_KEYDOWN: u16 = 1;
pub const XINPUT_KEYSTROKE_KEYUP: u16 = 2;

pub const VK_PAD_A: u16 = 0x5800;
pub const VK_PAD_B: u16 = 0x5801;
pub const VK_PAD_X: u16 = 0x5802;
pub const VK_PAD_Y: u16 = 0x5803;
pub const VK_PAD_RSHOULDER: u16 = 0x5804;
pub const VK_PAD_LSHOULDER: u16 = 0x5805;
pub const VK_PAD_LTRIGGER: u16 = 0x5806;
pub const VK_PAD_RTRIGGER: u16 = 0x5807;
pub const VK_PAD_DPAD_UP: u16 = 0x5810;
pub const VK_PAD_DPAD_DOWN: u16 = 0x5811;
pub const VK_PAD_DPAD_LEFT: u16 = 0x5812;
pub const VK_PAD_DPAD_RIGHT: u16 = 0x5813;
pub const VK_PAD_START: u16 = 0x5814;
pub const VK_PAD_BACK: u16 = 0x5815;
pub const VK_PAD_LTHUMB_PRESS: u16 = 0x5816;
pub const VK_PAD_RTHUMB_PRESS: u16 = 0x5817;
pub const VK_PAD_LTHUMB_UP: u16 = 0x5820;
pub const VK_PAD_RTHUMB_UP: u16 = 0x5830;

/// XINPUT_STATE.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub packet: u32,
    pub gamepad: Gamepad,
}

/// XINPUT_VIBRATION.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Vibration {
    pub left: u16,
    pub right: u16,
}

/// XINPUT_CAPABILITIES.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub kind: u8,
    pub sub_kind: u8,
    pub flags: u16,
    pub gamepad: Gamepad,
    pub vibration: Vibration,
}

/// XINPUT_CAPABILITIES_EX (xinput1_4 ordinal 108).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapabilitiesEx {
    pub caps: Capabilities,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
    pub unknown1: u16,
    pub unknown2: u32,
}

/// XINPUT_KEYSTROKE.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Keystroke {
    pub virtual_key: u16,
    pub unicode: u16,
    pub flags: u16,
    pub user_index: u8,
    pub hid_code: u8,
}

/// XINPUT_BATTERY_INFORMATION.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Battery {
    pub kind: u8,
    pub level: u8,
}

const _: () = {
    assert!(size_of::<State>() == 16);
    assert!(size_of::<Capabilities>() == 20);
    assert!(size_of::<CapabilitiesEx>() == 32);
    assert!(size_of::<Keystroke>() == 8);
    assert!(size_of::<Battery>() == 2);
};

/// The per-process side of XInput: XInputEnable's switch, the last vibration per user (replayed
/// on enable), the last state each user's keystrokes were derived from, the process id rumble
/// requests carry (the service stops a request whose process stopped refreshing it).
pub struct XInput {
    enabled: AtomicBool,
    pid: AtomicU32,
    vibration: [AtomicU32; SLOTS],
    keys: Mutex<[Gamepad; SLOTS]>,
}

impl Default for XInput {
    fn default() -> Self {
        Self::new()
    }
}

impl XInput {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            pid: AtomicU32::new(0),
            vibration: [const { AtomicU32::new(0) }; SLOTS],
            keys: Mutex::new(
                [Gamepad {
                    buttons: 0,
                    left_trigger: 0,
                    right_trigger: 0,
                    thumb_lx: 0,
                    thumb_ly: 0,
                    thumb_rx: 0,
                    thumb_ry: 0,
                }; SLOTS],
            ),
        }
    }

    /// The process id stamped on this process's rumble requests (GetCurrentProcessId).
    pub fn set_pid(&self, pid: u32) {
        self.pid.store(pid, Ordering::Relaxed);
    }

    fn pad(t: &Table, index: u32) -> Result<Pad, u32> {
        if index as usize >= SLOTS {
            return Err(ERROR_BAD_ARGUMENTS);
        }
        // no consistent copy (a writer that died mid-update, a corrupted table): no pad
        match t.read(index as usize) {
            Some(p) if p.connected() => Ok(p),
            _ => Err(ERROR_DEVICE_NOT_CONNECTED),
        }
    }

    /// XInputGetState / XInputGetStateEx (`ex`: the guide button is reported). While disabled
    /// (XInputEnable(FALSE)) a connected pad reads neutral, as on Windows.
    pub fn get_state(&self, t: &Table, index: u32, ex: bool) -> Result<State, u32> {
        let p = Self::pad(t, index)?;
        let mut g = if self.enabled.load(Ordering::Relaxed) {
            p.gamepad
        } else {
            Gamepad::default()
        };
        if !ex {
            g.buttons &= !button::GUIDE;
        }
        Ok(State {
            packet: p.packet,
            gamepad: g,
        })
    }

    /// XInputSetState: kept per user; sent to the controller unless XInput is disabled.
    pub fn set_state(&self, t: &Table, index: u32, v: Vibration) -> u32 {
        if let Err(e) = Self::pad(t, index) {
            return e;
        }
        let i = index as usize;
        self.vibration[i].store(
            u32::from(v.left) | u32::from(v.right) << 16,
            Ordering::Relaxed,
        );
        if self.enabled.load(Ordering::Relaxed) {
            t.set_rumble(i, v.left, v.right, self.pid.load(Ordering::Relaxed));
        }
        ERROR_SUCCESS
    }

    /// XInputEnable: disabling stops the motors (the requested speeds are kept and replayed when
    /// enabled again) and makes the state neutral.
    pub fn enable(&self, t: Option<&Table>, on: bool) {
        let was = self.enabled.swap(on, Ordering::Relaxed);
        let Some(t) = t else { return };
        if was == on {
            return;
        }
        for i in 0..SLOTS {
            if t.read(i).is_some_and(|p| p.connected()) {
                let v = self.vibration[i].load(Ordering::Relaxed);
                let (l, r) = if on {
                    (v as u16, (v >> 16) as u16)
                } else {
                    (0, 0)
                };
                t.set_rumble(i, l, r, self.pid.load(Ordering::Relaxed));
            }
        }
    }

    /// XInputGetCapabilitiesEx (XInputGetCapabilities is its `caps`). The values are what an
    /// Xbox 360 pad reports on Windows (buttons 0xF3FF, triggers 0xFF, sticks 0xFFC0: 10 bits
    /// of resolution, motors 0xFF), not Wine's placeholder resolutions. Flags other than 0 and
    /// XINPUT_FLAG_GAMEPAD are ERROR_BAD_ARGUMENTS, as on Windows (Wine ignores them).
    pub fn capabilities(&self, t: &Table, index: u32, flags: u32) -> Result<CapabilitiesEx, u32> {
        if index as usize >= SLOTS || flags & !XINPUT_FLAG_GAMEPAD != 0 {
            return Err(ERROR_BAD_ARGUMENTS);
        }
        let p = Self::pad(t, index)?;
        let ffb = p.flags & F_FFB != 0;
        let res = 0xFFC0u16 as i16;
        let caps = Capabilities {
            kind: XINPUT_DEVTYPE_GAMEPAD,
            sub_kind: XINPUT_DEVSUBTYPE_GAMEPAD,
            flags: if ffb { XINPUT_CAPS_FFB_SUPPORTED } else { 0 }
                | if p.flags & F_WIRELESS != 0 {
                    XINPUT_CAPS_WIRELESS
                } else {
                    0
                },
            gamepad: Gamepad {
                buttons: p.caps_buttons,
                left_trigger: 0xFF,
                right_trigger: 0xFF,
                thumb_lx: res,
                thumb_ly: res,
                thumb_rx: res,
                thumb_ry: res,
            },
            vibration: if ffb {
                Vibration {
                    left: 0xFF,
                    right: 0xFF,
                }
            } else {
                Vibration::default()
            },
        };
        Ok(CapabilitiesEx {
            caps,
            vendor: p.vendor,
            product: p.product,
            ..CapabilitiesEx::default()
        })
    }

    /// XInputGetBatteryInformation: a headset is never there; a pad reports its battery (wired
    /// pads: wired, full). Disconnected: type and level 0 with ERROR_DEVICE_NOT_CONNECTED.
    pub fn battery(&self, t: &Table, index: u32, devtype: u8) -> (u32, Battery) {
        let off = Battery {
            kind: battery::TYPE_DISCONNECTED,
            level: battery::LEVEL_EMPTY,
        };
        match Self::pad(t, index) {
            Err(e) => (e, off),
            Ok(_) if devtype != BATTERY_DEVTYPE_GAMEPAD => (ERROR_SUCCESS, off),
            Ok(p) => (
                ERROR_SUCCESS,
                Battery {
                    kind: p.battery_type,
                    level: p.battery_level,
                },
            ),
        }
    }

    /// XInputGetDSoundAudioDeviceGuids: no headset, so both GUIDs are GUID_NULL.
    pub fn dsound_guids(&self, t: &Table, index: u32) -> u32 {
        match Self::pad(t, index) {
            Err(e) => e,
            Ok(_) => ERROR_SUCCESS,
        }
    }

    /// XInputGetKeystroke: one event per call from the difference between the pad's state and
    /// the state the last events described (Wine's order: buttons, triggers, left stick, right
    /// stick; sticks as 8 directions beyond 20000).
    pub fn keystroke(&self, t: &Table, index: u32) -> Result<Keystroke, u32> {
        if index >= SLOTS as u32 && index != XUSER_INDEX_ANY {
            return Err(ERROR_BAD_ARGUMENTS);
        }
        let mut keys = self
            .keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if index == XUSER_INDEX_ANY {
            for i in 0..SLOTS as u32 {
                if let Ok(k) = self.keystroke_one(t, i, &mut keys[i as usize]) {
                    return Ok(k);
                }
            }
            return Err(ERROR_EMPTY);
        }
        self.keystroke_one(t, index, &mut keys[index as usize])
    }

    fn keystroke_one(&self, t: &Table, index: u32, last: &mut Gamepad) -> Result<Keystroke, u32> {
        let cur = self.get_state(t, index, false)?.gamepad;
        let ev = |vk, down: bool| Keystroke {
            virtual_key: vk,
            flags: if down {
                XINPUT_KEYSTROKE_KEYDOWN
            } else {
                XINPUT_KEYSTROKE_KEYUP
            },
            user_index: index as u8,
            ..Keystroke::default()
        };
        use button as b;
        const BUTTONS: [(u16, u16); 14] = [
            (b::DPAD_UP, VK_PAD_DPAD_UP),
            (b::DPAD_DOWN, VK_PAD_DPAD_DOWN),
            (b::DPAD_LEFT, VK_PAD_DPAD_LEFT),
            (b::DPAD_RIGHT, VK_PAD_DPAD_RIGHT),
            (b::START, VK_PAD_START),
            (b::BACK, VK_PAD_BACK),
            (b::LEFT_THUMB, VK_PAD_LTHUMB_PRESS),
            (b::RIGHT_THUMB, VK_PAD_RTHUMB_PRESS),
            (b::LEFT_SHOULDER, VK_PAD_LSHOULDER),
            (b::RIGHT_SHOULDER, VK_PAD_RSHOULDER),
            (b::A, VK_PAD_A),
            (b::B, VK_PAD_B),
            (b::X, VK_PAD_X),
            (b::Y, VK_PAD_Y),
        ];
        for (mask, vk) in BUTTONS {
            if (cur.buttons ^ last.buttons) & mask != 0 {
                let down = cur.buttons & mask != 0;
                last.buttons = (last.buttons & !mask) | (cur.buttons & mask);
                return Ok(ev(vk, down));
            }
        }
        let on = |v: u8| v > 30;
        if on(cur.left_trigger) != on(last.left_trigger) {
            last.left_trigger = cur.left_trigger;
            return Ok(ev(VK_PAD_LTRIGGER, on(cur.left_trigger)));
        }
        if on(cur.right_trigger) != on(last.right_trigger) {
            last.right_trigger = cur.right_trigger;
            return Ok(ev(VK_PAD_RTRIGGER, on(cur.right_trigger)));
        }
        if let Some(k) = stick(
            (cur.thumb_lx, cur.thumb_ly),
            (&mut last.thumb_lx, &mut last.thumb_ly),
            VK_PAD_LTHUMB_UP,
        ) {
            return Ok(ev(k.0, k.1));
        }
        if let Some(k) = stick(
            (cur.thumb_rx, cur.thumb_ry),
            (&mut last.thumb_rx, &mut last.thumb_ry),
            VK_PAD_RTHUMB_UP,
        ) {
            return Ok(ev(k.0, k.1));
        }
        Err(ERROR_EMPTY)
    }
}

/// -1 / 0 / 1 for a stick axis beyond +-20000.
fn zone(v: i16) -> i8 {
    if v > 20000 {
        1
    } else if v < -20000 {
        -1
    } else {
        0
    }
}

/// The stick's direction key (base + UP, DOWN, RIGHT, LEFT, UPLEFT, UPRIGHT, DOWNRIGHT, DOWNLEFT).
fn direction(x: i16, y: i16, base: u16) -> Option<u16> {
    let off = match (zone(x), zone(y)) {
        (0, 0) => return None,
        (_, 1) if zone(x) == 0 => 0,
        (_, -1) if zone(x) == 0 => 1,
        (1, 0) => 2,
        (-1, 0) => 3,
        (-1, 1) => 4,
        (1, 1) => 5,
        (1, -1) => 6,
        _ => 7,
    };
    Some(base + off)
}

/// A direction change: first the old key's KEYUP (the remembered position goes to the centre),
/// then the new key's KEYDOWN on the next call.
fn stick(cur: (i16, i16), last: (&mut i16, &mut i16), base: u16) -> Option<(u16, bool)> {
    let now = direction(cur.0, cur.1, base);
    let before = direction(*last.0, *last.1, base);
    if now == before {
        (*last.0, *last.1) = cur;
        return None;
    }
    if let Some(k) = before {
        (*last.0, *last.1) = (0, 0);
        return Some((k, false));
    }
    (*last.0, *last.1) = cur;
    now.map(|k| (k, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_padtable::{F_CONNECTED, HeapTable, SlotWriter};

    /// The fake controller source: a heap table and the service's writer.
    struct Fake {
        h: HeapTable,
        w: SlotWriter,
    }

    impl Fake {
        fn new() -> Self {
            let h = HeapTable::new();
            h.table().init(1, 0);
            Self {
                h,
                w: SlotWriter::default(),
            }
        }
        fn t(&self) -> Table {
            self.h.table()
        }
        fn set(&mut self, slot: usize, g: Gamepad, flags: u32) {
            let t = self.h.table();
            self.w.update(
                &t,
                slot,
                Pad {
                    flags: F_CONNECTED | flags,
                    gamepad: g,
                    vendor: 0x045E,
                    product: 0x028E,
                    battery_type: battery::TYPE_WIRED,
                    battery_level: battery::LEVEL_FULL,
                    caps_buttons: button::ALL,
                    ..Pad::default()
                },
            );
        }
    }

    #[test]
    fn not_connected_and_bad_arguments_as_wine() {
        let f = Fake::new();
        let x = XInput::new();
        let t = f.t();
        for i in 0..4 {
            assert_eq!(x.get_state(&t, i, false), Err(ERROR_DEVICE_NOT_CONNECTED));
            assert_eq!(
                x.set_state(&t, i, Vibration::default()),
                ERROR_DEVICE_NOT_CONNECTED
            );
            assert_eq!(x.capabilities(&t, i, 1), Err(ERROR_DEVICE_NOT_CONNECTED));
            assert_eq!(x.keystroke(&t, i), Err(ERROR_DEVICE_NOT_CONNECTED));
            assert_eq!(x.dsound_guids(&t, i), ERROR_DEVICE_NOT_CONNECTED);
            let (e, b) = x.battery(&t, i, 0);
            assert_eq!((e, b), (ERROR_DEVICE_NOT_CONNECTED, Battery::default()));
        }
        for i in [4, 5, 0xFF] {
            assert_eq!(x.get_state(&t, i, true), Err(ERROR_BAD_ARGUMENTS));
            assert_eq!(
                x.set_state(&t, i, Vibration::default()),
                ERROR_BAD_ARGUMENTS
            );
            assert_eq!(x.capabilities(&t, i, 0), Err(ERROR_BAD_ARGUMENTS));
            assert_eq!(x.battery(&t, i, 0).0, ERROR_BAD_ARGUMENTS);
        }
        assert_eq!(x.keystroke(&t, 5), Err(ERROR_BAD_ARGUMENTS));
        assert_eq!(x.keystroke(&t, XUSER_INDEX_ANY), Err(ERROR_EMPTY));
        // capability flags other than 0 / XINPUT_FLAG_GAMEPAD, as Windows
        for flags in [2, 0x8000_0000, XINPUT_FLAG_GAMEPAD | 4] {
            assert_eq!(x.capabilities(&t, 0, flags), Err(ERROR_BAD_ARGUMENTS));
        }
    }

    #[test]
    fn state_packets_guide_and_enable() {
        let mut f = Fake::new();
        let x = XInput::new();
        x.set_pid(7);
        let g = Gamepad {
            buttons: button::A | button::GUIDE,
            thumb_lx: -32768,
            right_trigger: 255,
            ..Gamepad::default()
        };
        f.set(1, g, F_FFB);
        let t = f.t();
        let s = x.get_state(&t, 1, false).unwrap();
        assert_eq!(s.gamepad.buttons, button::A, "no guide without Ex");
        assert_eq!(s.packet, 1);
        assert_eq!(x.get_state(&t, 1, true).unwrap().gamepad, g);
        f.set(
            1,
            Gamepad {
                buttons: button::B,
                ..g
            },
            F_FFB,
        );
        assert_eq!(x.get_state(&t, 1, true).unwrap().packet, 2);
        // XInputEnable(FALSE): neutral data, motors stopped, request replayed on enable
        assert_eq!(
            x.set_state(
                &t,
                1,
                Vibration {
                    left: 100,
                    right: 200
                }
            ),
            0
        );
        assert_eq!((t.rumble(1).1, t.rumble(1).2), (100, 200));
        assert_eq!(t.rumble_writer(1), 7, "the request carries the process id");
        x.enable(Some(&t), false);
        assert_eq!((t.rumble(1).1, t.rumble(1).2), (0, 0));
        assert_eq!(
            x.get_state(&t, 1, true).unwrap().gamepad,
            Gamepad::default()
        );
        assert_eq!(
            x.set_state(
                &t,
                1,
                Vibration {
                    left: 65535,
                    right: 65535
                }
            ),
            0
        );
        assert_eq!(
            (t.rumble(1).1, t.rumble(1).2),
            (0, 0),
            "queued while disabled"
        );
        x.enable(Some(&t), true);
        assert_eq!((t.rumble(1).1, t.rumble(1).2), (65535, 65535));
    }

    /// A slot left mid-update for good (writer killed, or a corrupted page): every call answers
    /// "not connected" in bounded time, never spins.
    #[test]
    fn stuck_writer_reads_as_disconnected() {
        use std::sync::atomic::AtomicU32;
        use vmmate_padtable::{HEADER_WORDS, RUMBLE_WORDS, SLOT_WORDS, TABLE_WORDS};
        let state: Vec<AtomicU32> = (0..TABLE_WORDS).map(|_| AtomicU32::new(0)).collect();
        let rumble: Vec<AtomicU32> = (0..RUMBLE_WORDS).map(|_| AtomicU32::new(0)).collect();
        // SAFETY: TABLE_WORDS and RUMBLE_WORDS atomic words alive for the test.
        let t =
            unsafe { Table::from_ptrs(state.as_ptr().cast(), rumble.as_ptr().cast_mut().cast()) };
        t.init(1, 0);
        SlotWriter::default().update(
            &t,
            2,
            Pad {
                flags: F_CONNECTED,
                ..Pad::default()
            },
        );
        let x = XInput::new();
        assert!(x.get_state(&t, 2, false).is_ok());
        state[HEADER_WORDS + 2 * SLOT_WORDS].fetch_add(1, Ordering::Relaxed);
        let start = std::time::Instant::now();
        assert_eq!(x.get_state(&t, 2, false), Err(ERROR_DEVICE_NOT_CONNECTED));
        assert_eq!(x.capabilities(&t, 2, 0), Err(ERROR_DEVICE_NOT_CONNECTED));
        x.enable(Some(&t), false);
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn capabilities_and_battery() {
        let mut f = Fake::new();
        let x = XInput::new();
        f.set(0, Gamepad::default(), F_FFB);
        f.set(2, Gamepad::default(), 0);
        let t = f.t();
        let c = x.capabilities(&t, 0, XINPUT_FLAG_GAMEPAD).unwrap();
        assert_eq!(
            (c.caps.kind, c.caps.sub_kind, c.caps.flags),
            (1, 1, XINPUT_CAPS_FFB_SUPPORTED)
        );
        assert_eq!(c.caps.gamepad.buttons, 0xF3FF);
        assert_eq!(c.caps.gamepad.thumb_lx as u16, 0xFFC0);
        assert_eq!(
            c.caps.vibration,
            Vibration {
                left: 255,
                right: 255
            }
        );
        assert_eq!((c.vendor, c.product), (0x045E, 0x028E));
        let c2 = x.capabilities(&t, 2, 0).unwrap();
        assert_eq!(
            (c2.caps.flags, c2.caps.vibration),
            (0, Vibration::default())
        );
        assert_eq!(
            x.battery(&t, 0, BATTERY_DEVTYPE_GAMEPAD),
            (
                0,
                Battery {
                    kind: battery::TYPE_WIRED,
                    level: battery::LEVEL_FULL
                }
            )
        );
        assert_eq!(
            x.battery(&t, 0, BATTERY_DEVTYPE_HEADSET),
            (0, Battery::default())
        );
        assert_eq!(x.dsound_guids(&t, 0), ERROR_SUCCESS);
    }

    #[test]
    fn keystrokes_in_wine_order() {
        let mut f = Fake::new();
        let x = XInput::new();
        let t = f.t();
        f.set(0, Gamepad::default(), 0);
        assert_eq!(x.keystroke(&t, 0), Err(ERROR_EMPTY));
        f.set(
            0,
            Gamepad {
                buttons: button::A | button::DPAD_UP,
                left_trigger: 31,
                thumb_lx: 30000,
                thumb_ly: 30000,
                ..Gamepad::default()
            },
            0,
        );
        let k = |x: &XInput| x.keystroke(&t, 0).map(|k| (k.virtual_key, k.flags));
        let down = XINPUT_KEYSTROKE_KEYDOWN;
        let up = XINPUT_KEYSTROKE_KEYUP;
        assert_eq!(k(&x), Ok((VK_PAD_DPAD_UP, down)));
        assert_eq!(k(&x), Ok((VK_PAD_A, down)));
        assert_eq!(k(&x), Ok((VK_PAD_LTRIGGER, down)));
        assert_eq!(k(&x), Ok((VK_PAD_LTHUMB_UP + 5, down)), "up-right");
        assert_eq!(k(&x), Err(ERROR_EMPTY));
        // stick to the left: KEYUP of up-right, then KEYDOWN of left
        f.set(
            0,
            Gamepad {
                buttons: button::A | button::DPAD_UP,
                left_trigger: 31,
                thumb_lx: -30000,
                ..Gamepad::default()
            },
            0,
        );
        assert_eq!(k(&x), Ok((VK_PAD_LTHUMB_UP + 5, up)));
        assert_eq!(k(&x), Ok((VK_PAD_LTHUMB_UP + 3, down)));
        f.set(0, Gamepad::default(), 0);
        assert_eq!(k(&x), Ok((VK_PAD_DPAD_UP, up)));
        assert_eq!(k(&x), Ok((VK_PAD_A, up)));
        assert_eq!(k(&x), Ok((VK_PAD_LTRIGGER, up)));
        assert_eq!(k(&x), Ok((VK_PAD_LTHUMB_UP + 3, up)));
        assert_eq!(k(&x), Err(ERROR_EMPTY));
        // XUSER_INDEX_ANY finds user 3's event
        f.set(
            3,
            Gamepad {
                buttons: button::Y,
                ..Gamepad::default()
            },
            0,
        );
        let any = x.keystroke(&t, XUSER_INDEX_ANY).unwrap();
        assert_eq!((any.virtual_key, any.user_index), (VK_PAD_Y, 3));
    }

    #[test]
    fn directions() {
        let b = VK_PAD_RTHUMB_UP;
        assert_eq!(direction(0, 0, b), None);
        assert_eq!(direction(0, 25000, b), Some(b));
        assert_eq!(direction(0, -25000, b), Some(b + 1));
        assert_eq!(direction(25000, 0, b), Some(b + 2));
        assert_eq!(direction(-25000, 0, b), Some(b + 3));
        assert_eq!(direction(-25000, 25000, b), Some(b + 4));
        assert_eq!(direction(25000, 25000, b), Some(b + 5));
        assert_eq!(direction(25000, -25000, b), Some(b + 6));
        assert_eq!(direction(-25000, -25000, b), Some(b + 7));
        assert_eq!(direction(20000, 0, b), None, "threshold is exclusive");
    }
}
