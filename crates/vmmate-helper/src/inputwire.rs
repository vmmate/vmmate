//! The input records the on-screen presenter (`crates/vmmate-present`, native, outside the
//! sandbox) sends to the in-environment input pump (`helper.exe NUL input`, `pump.rs`) over
//! the pump's stdin: what the person at the Mac does in a presented window, as Windows
//! input. Fixed 16-byte little-endian records; anything malformed is skipped. Records are
//! never logged or stored by either side (a person may be typing a password).

pub const RECORD: usize = 16;

/// What one record asks the pump to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// Pointer to (x, y), Windows virtual-screen pixels.
    Move { x: i32, y: i32 },
    /// A mouse button at (x, y): 0 left, 1 right, 2 middle.
    Button {
        x: i32,
        y: i32,
        button: u8,
        down: bool,
    },
    /// Wheel at (x, y): `delta` in WHEEL_DELTA (120) units per notch, positive = away from
    /// the user / right.
    Wheel {
        x: i32,
        y: i32,
        delta: i32,
        horizontal: bool,
    },
    /// A virtual key (VK_*) down or up; `extended` for the arrow/navigation block.
    Key { vk: u16, down: bool, extended: bool },
    /// One UTF-16 code unit typed (KEYEVENTF_UNICODE down and up).
    Char { unit: u16 },
    /// The person made top-level window `hwnd` the Mac key window: make it the foreground
    /// window, so Windows' window order (which decides where clicks land) follows the Mac's.
    Activate { hwnd: u32 },
    /// The person moved or resized window `hwnd` from the Mac side (title bar, resize corner):
    /// its new window rect, Windows virtual-screen pixels. `size` false: a move only.
    Place {
        hwnd: u32,
        x: i16,
        y: i16,
        w: u16,
        h: u16,
        size: bool,
    },
    /// A Mac title-bar button or Dock action on window `hwnd`.
    SysCommand { hwnd: u32, cmd: SysCmd },
}

/// What [`Input::SysCommand`] asks for (WM_SYSCOMMAND's SC_*).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysCmd {
    Close,
    Minimize,
    Restore,
    Maximize,
    /// Not a WM_SYSCOMMAND: end the window's process (TerminateProcess), the person's second
    /// Quit of an app that ignored the first (its windows' Close). Never the shell's windows.
    Terminate,
}

const MOVE: u8 = 1;
const BUTTON: u8 = 2;
const WHEEL: u8 = 3;
const KEY: u8 = 4;
const CHAR: u8 = 5;
const ACTIVATE: u8 = 6;
const PLACE: u8 = 7;
const SYSCMD: u8 = 8;

impl Input {
    #[cfg_attr(
        windows,
        allow(
            dead_code,
            reason = "the presenter encodes, the helper's pump only decodes"
        )
    )]
    pub fn encode(self) -> [u8; RECORD] {
        let (kind, flags, a, b, c): (u8, u8, i32, i32, u32) = match self {
            Input::Move { x, y } => (MOVE, 0, x, y, 0),
            Input::Button { x, y, button, down } => (BUTTON, button, x, y, down as u32),
            Input::Wheel {
                x,
                y,
                delta,
                horizontal,
            } => (WHEEL, horizontal as u8, x, y, delta as u32),
            Input::Key { vk, down, extended } => (KEY, extended as u8, vk as i32, 0, down as u32),
            Input::Char { unit } => (CHAR, 0, unit as i32, 0, 0),
            Input::Activate { hwnd } => (ACTIVATE, 0, hwnd as i32, 0, 0),
            Input::Place {
                hwnd,
                x,
                y,
                w,
                h,
                size,
            } => (
                PLACE,
                size as u8,
                hwnd as i32,
                (x as u16 as i32) | ((y as u16 as i32) << 16),
                u32::from(w) | (u32::from(h) << 16),
            ),
            Input::SysCommand { hwnd, cmd } => {
                let c = match cmd {
                    SysCmd::Close => 0,
                    SysCmd::Minimize => 1,
                    SysCmd::Restore => 2,
                    SysCmd::Maximize => 3,
                    SysCmd::Terminate => 4,
                };
                (SYSCMD, 0, hwnd as i32, c, 0)
            }
        };
        let mut r = [0u8; RECORD];
        r[0] = kind;
        r[1] = flags;
        r[4..8].copy_from_slice(&a.to_le_bytes());
        r[8..12].copy_from_slice(&b.to_le_bytes());
        r[12..16].copy_from_slice(&c.to_le_bytes());
        r
    }

    pub fn decode(r: &[u8; RECORD]) -> Option<Input> {
        let a = i32::from_le_bytes([r[4], r[5], r[6], r[7]]);
        let b = i32::from_le_bytes([r[8], r[9], r[10], r[11]]);
        let c = u32::from_le_bytes([r[12], r[13], r[14], r[15]]);
        let in_screen = |v: i32| (-32768..=32767).contains(&v);
        match r[0] {
            MOVE if in_screen(a) && in_screen(b) => Some(Input::Move { x: a, y: b }),
            BUTTON if in_screen(a) && in_screen(b) && r[1] <= 2 && c <= 1 => Some(Input::Button {
                x: a,
                y: b,
                button: r[1],
                down: c == 1,
            }),
            WHEEL if in_screen(a) && in_screen(b) && r[1] <= 1 => {
                let delta = (c as i32).clamp(-120 * 50, 120 * 50);
                Some(Input::Wheel {
                    x: a,
                    y: b,
                    delta,
                    horizontal: r[1] == 1,
                })
            }
            KEY if (1..=0xFE).contains(&a) && c <= 1 && r[1] <= 1 => Some(Input::Key {
                vk: a as u16,
                down: c == 1,
                extended: r[1] == 1,
            }),
            CHAR if (1..=0xFFFF).contains(&a) => Some(Input::Char { unit: a as u16 }),
            ACTIVATE if a != 0 => Some(Input::Activate { hwnd: a as u32 }),
            PLACE if a != 0 && r[1] <= 1 => {
                let (w, h) = (c as u16, (c >> 16) as u16);
                (w > 0 && h > 0).then_some(Input::Place {
                    hwnd: a as u32,
                    x: b as u16 as i16,
                    y: (b >> 16) as u16 as i16,
                    w,
                    h,
                    size: r[1] == 1,
                })
            }
            SYSCMD if a != 0 => Some(Input::SysCommand {
                hwnd: a as u32,
                cmd: match b {
                    0 => SysCmd::Close,
                    1 => SysCmd::Minimize,
                    2 => SysCmd::Restore,
                    3 => SysCmd::Maximize,
                    4 => SysCmd::Terminate,
                    _ => return None,
                },
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_rejects() {
        for i in [
            Input::Move { x: 10, y: -5 },
            Input::Button {
                x: 1,
                y: 2,
                button: 1,
                down: true,
            },
            Input::Wheel {
                x: 0,
                y: 0,
                delta: -240,
                horizontal: false,
            },
            Input::Key {
                vk: 0x0D,
                down: false,
                extended: false,
            },
            Input::Key {
                vk: 0x25,
                down: true,
                extended: true,
            },
            Input::Char { unit: 'é' as u16 },
            Input::Activate { hwnd: 0x1_00a4 },
            Input::Place {
                hwnd: 0x2_0040,
                x: -8,
                y: 37,
                w: 3024,
                h: 1890,
                size: true,
            },
            Input::Place {
                hwnd: 0x2_0040,
                x: 32767,
                y: -32768,
                w: 1,
                h: 65535,
                size: false,
            },
            Input::SysCommand {
                hwnd: 0x30,
                cmd: SysCmd::Close,
            },
            Input::SysCommand {
                hwnd: 0x30,
                cmd: SysCmd::Maximize,
            },
            Input::SysCommand {
                hwnd: 0x30,
                cmd: SysCmd::Terminate,
            },
        ] {
            assert_eq!(Input::decode(&i.encode()), Some(i));
        }
        let mut bad = Input::Button {
            x: 1,
            y: 2,
            button: 1,
            down: true,
        }
        .encode();
        bad[1] = 7;
        assert_eq!(Input::decode(&bad), None);
        assert_eq!(Input::decode(&[0u8; RECORD]), None);
        assert_eq!(Input::decode(&[9u8; RECORD]), None);
        let mut k = Input::Key {
            vk: 0x41,
            down: true,
            extended: false,
        }
        .encode();
        k[4] = 0;
        assert_eq!(Input::decode(&k), None, "VK 0 is not a key");
        // no window, no size, an unknown command
        assert_eq!(Input::decode(&Input::Activate { hwnd: 0 }.encode()), None);
        let mut p = Input::Place {
            hwnd: 4,
            x: 0,
            y: 0,
            w: 10,
            h: 10,
            size: true,
        }
        .encode();
        p[12] = 0;
        p[13] = 0;
        assert_eq!(Input::decode(&p), None, "zero width");
        let mut c = Input::SysCommand {
            hwnd: 4,
            cmd: SysCmd::Close,
        }
        .encode();
        c[8] = 9;
        assert_eq!(Input::decode(&c), None);
    }
}
