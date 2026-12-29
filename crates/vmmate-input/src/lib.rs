//! vmmate's game input core (docs/designs/wine-exit.md §6 rank 10).
//!
//! Game controllers reach Windows programs through the **pad table** of each environment
//! (`C:\windows\vmmate\input\pads.bin`, read-only to games, and `rumble.bin`): the host service
//! `vmmate-pads` (GameController.framework on macOS, [`gc`]) writes each controller's state into a
//! slot, and the Rust XInput modules (crates/vmmate-xinput) read it without a lock, a system call
//! or a thread of their own: `XInputGetState` is a seqlock read of a few words. Rumble goes the
//! other way (the module writes the motor speeds into `rumble.bin`, the service plays them with
//! CoreHaptics and stops them when the writing game is gone).
//!
//! The protocol itself (layout, seqlock, file names) is the LGPL crate `vmmate-padtable`, which
//! the XInput DLLs link; it is re-exported here. This crate adds the service side: the
//! GameController -> XINPUT_GAMEPAD mapping, the table files ([`host`]) and the service ([`gc`]).
//!
//! No Input Monitoring (TCC): the service uses only GameController.framework, which asks for no
//! permission for game controllers; it never opens IOHIDManager on keyboards or mice.

pub use vmmate_padtable::*;

#[cfg(target_os = "macos")]
pub mod gc;
#[cfg(target_os = "macos")]
pub mod host;

/// XINPUT_BATTERY_INFORMATION's BatteryType / BatteryLevel, and the GameController mapping.
pub mod battery {
    pub use vmmate_padtable::battery::*;

    /// A GameController battery (level 0..1, `GCDeviceBatteryState`: -1 unknown, 0 discharging,
    /// 1 charging, 2 full) as XInput reports a rechargeable pad; `None` (no battery API): wired.
    #[must_use]
    pub fn from_gc(b: Option<(f32, i64)>) -> (u8, u8) {
        let Some((level, state)) = b else {
            return (TYPE_WIRED, LEVEL_FULL);
        };
        if state == 2 {
            return (TYPE_NIMH, LEVEL_FULL);
        }
        let l = if level <= 0.05 {
            LEVEL_EMPTY
        } else if level < 0.40 {
            LEVEL_LOW
        } else if level < 0.70 {
            LEVEL_MEDIUM
        } else {
            LEVEL_FULL
        };
        (TYPE_NIMH, l)
    }
}

/// One controller's inputs as GameController's extended gamepad profile gives them (buttons
/// pressed, axes -1..1 with up positive, triggers 0..1).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub a: bool,
    pub b: bool,
    pub x: bool,
    pub y: bool,
    pub left_shoulder: bool,
    pub right_shoulder: bool,
    /// `buttonOptions` (View / Share / Select).
    pub back: bool,
    /// `buttonMenu` (Menu / Options / Start).
    pub start: bool,
    /// `buttonHome` (Xbox / PS button).
    pub guide: bool,
    pub left_thumb: bool,
    pub right_thumb: bool,
    pub dpad_up: bool,
    pub dpad_down: bool,
    pub dpad_left: bool,
    pub dpad_right: bool,
    pub left_x: f32,
    pub left_y: f32,
    pub right_x: f32,
    pub right_y: f32,
    pub left_trigger: f32,
    pub right_trigger: f32,
}

/// -1..1 -> -32768..32767 (both ends reached; NaN -> 0).
#[must_use]
pub fn axis(v: f32) -> i16 {
    if v.is_nan() {
        return 0;
    }
    let v = v.clamp(-1.0, 1.0);
    if v >= 0.0 {
        (v * 32767.0).round() as i16
    } else {
        (v * 32768.0).round().max(-32768.0) as i16
    }
}

/// 0..1 -> 0..255.
#[must_use]
pub fn trigger(v: f32) -> u8 {
    if v.is_nan() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

impl Snapshot {
    /// The XINPUT_GAMEPAD a Windows game sees. No dead zone is applied: XInput reports raw
    /// values and games apply XINPUT_GAMEPAD_*_THUMB_DEADZONE themselves (GameController's own
    /// small hardware dead zone stays, it cannot be turned off).
    #[must_use]
    pub fn gamepad(&self) -> Gamepad {
        use button as b;
        let bits = [
            (self.dpad_up, b::DPAD_UP),
            (self.dpad_down, b::DPAD_DOWN),
            (self.dpad_left, b::DPAD_LEFT),
            (self.dpad_right, b::DPAD_RIGHT),
            (self.start, b::START),
            (self.back, b::BACK),
            (self.left_thumb, b::LEFT_THUMB),
            (self.right_thumb, b::RIGHT_THUMB),
            (self.left_shoulder, b::LEFT_SHOULDER),
            (self.right_shoulder, b::RIGHT_SHOULDER),
            (self.guide, b::GUIDE),
            (self.a, b::A),
            (self.b, b::B),
            (self.x, b::X),
            (self.y, b::Y),
        ];
        Gamepad {
            buttons: bits
                .iter()
                .filter(|(on, _)| *on)
                .fold(0, |m, (_, bit)| m | bit),
            left_trigger: trigger(self.left_trigger),
            right_trigger: trigger(self.right_trigger),
            thumb_lx: axis(self.left_x),
            thumb_ly: axis(self.left_y),
            thumb_rx: axis(self.right_x),
            thumb_ry: axis(self.right_y),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping() {
        assert_eq!(axis(1.0), 32767);
        assert_eq!(axis(-1.0), -32768);
        assert_eq!(axis(0.0), 0);
        assert_eq!(axis(2.0), 32767);
        assert_eq!(axis(f32::NAN), 0);
        assert_eq!(axis(0.5), 16384);
        assert_eq!(axis(-0.5), -16384);
        assert_eq!(trigger(1.0), 255);
        assert_eq!(trigger(-1.0), 0);
        assert_eq!(trigger(0.5), 128);
        let s = Snapshot {
            a: true,
            guide: true,
            dpad_left: true,
            start: true,
            left_y: 1.0,
            right_trigger: 1.0,
            ..Snapshot::default()
        };
        let g = s.gamepad();
        assert_eq!(
            g.buttons,
            button::A | button::GUIDE | button::DPAD_LEFT | button::START
        );
        assert_eq!(
            (g.thumb_ly, g.right_trigger, g.left_trigger),
            (32767, 255, 0)
        );
    }

    #[test]
    fn battery_mapping() {
        use battery::*;
        assert_eq!(from_gc(None), (TYPE_WIRED, LEVEL_FULL));
        assert_eq!(from_gc(Some((0.01, 0))), (TYPE_NIMH, LEVEL_EMPTY));
        assert_eq!(from_gc(Some((0.3, 0))), (TYPE_NIMH, LEVEL_LOW));
        assert_eq!(from_gc(Some((0.5, 1))), (TYPE_NIMH, LEVEL_MEDIUM));
        assert_eq!(from_gc(Some((0.9, 0))), (TYPE_NIMH, LEVEL_FULL));
        assert_eq!(from_gc(Some((0.1, 2))), (TYPE_NIMH, LEVEL_FULL));
    }
}
