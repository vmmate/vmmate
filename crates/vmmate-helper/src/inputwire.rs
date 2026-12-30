//! The input records the on-screen presenter (`crates/vmmate-present`, native, outside the
//! sandbox) sends to the in-environment input pump (`helper.exe NUL input`, `pump.rs`) over
//! the pump's stdin: what the person at the Mac does in a presented window, as Windows
//! input, plus plain UTF-16 text read from the Mac clipboard on Command-V (or Edit > Paste)
//! and `ClipMark` notices when the Mac clipboard's change count moves. Fixed 16-byte
//! little-endian records; anything malformed is skipped. Records are never logged or stored
//! by either side (a person may be typing or pasting a password).

pub const RECORD: usize = 16;
/// Largest pasted text, in UTF-16 code units.
pub const PASTE_MAX: usize = 1 << 18;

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
    /// The Mac clipboard's change count moved before a window got the keyboard: note Windows'
    /// clipboard sequence number so a later paste only replaces it if Windows did not copy since.
    ClipMark,
    /// Start of UTF-16 text (`units`, `1..=PASTE_MAX`) being pasted from the Mac clipboard.
    PasteBegin { units: u32 },
    /// Up to 6 UTF-16 code units of the text being pasted (`n` in `1..=6`; unused entries 0).
    PasteText { n: u8, units: [u16; 6] },
    /// End of the pasted text (`units`, `1..=PASTE_MAX`, matching [`Input::PasteBegin`]).
    PasteEnd { units: u32 },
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
const CLIP_MARK: u8 = 9;
const PASTE_BEGIN: u8 = 10;
const PASTE_TEXT: u8 = 11;
const PASTE_END: u8 = 12;

impl Input {
    #[cfg_attr(
        windows,
        allow(
            dead_code,
            reason = "the presenter encodes, the helper's pump only decodes"
        )
    )]
    pub fn encode(self) -> [u8; RECORD] {
        if let Input::PasteText { n, units } = self {
            let mut r = [0u8; RECORD];
            r[0] = PASTE_TEXT;
            r[1] = n;
            for (i, u) in units.iter().enumerate() {
                let off = 4 + i * 2;
                r[off..off + 2].copy_from_slice(&u.to_le_bytes());
            }
            return r;
        }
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
            Input::ClipMark => (CLIP_MARK, 0, 0, 0, 0),
            Input::PasteBegin { units } => (PASTE_BEGIN, 0, units as i32, 0, 0),
            Input::PasteEnd { units } => (PASTE_END, 0, units as i32, 0, 0),
            Input::PasteText { .. } => unreachable!(),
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
        if r[0] == PASTE_TEXT {
            let n = r[1];
            if !(1..=6).contains(&n) || r[2] != 0 || r[3] != 0 {
                return None;
            }
            let mut units = [0u16; 6];
            for (i, slot) in units.iter_mut().enumerate() {
                let off = 4 + i * 2;
                *slot = u16::from_le_bytes([r[off], r[off + 1]]);
            }
            if units[usize::from(n)..].iter().any(|&u| u != 0) {
                return None;
            }
            return Some(Input::PasteText { n, units });
        }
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
            CLIP_MARK if r[1..] == [0u8; RECORD - 1] => Some(Input::ClipMark),
            PASTE_BEGIN
                if r[1..4] == [0, 0, 0]
                    && b == 0
                    && c == 0
                    && (1..=PASTE_MAX as u32).contains(&(a as u32)) =>
            {
                Some(Input::PasteBegin { units: a as u32 })
            }
            PASTE_END
                if r[1..4] == [0, 0, 0]
                    && b == 0
                    && c == 0
                    && (1..=PASTE_MAX as u32).contains(&(a as u32)) =>
            {
                Some(Input::PasteEnd { units: a as u32 })
            }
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

    #[test]
    fn paste_round_trip_and_rejects() {
        let copy_check = |i: Input| (i, i);
        for i in [
            Input::ClipMark,
            Input::PasteBegin { units: 1 },
            Input::PasteBegin {
                units: PASTE_MAX as u32,
            },
            Input::PasteText {
                n: 1,
                units: [0x0041, 0, 0, 0, 0, 0],
            },
            Input::PasteText {
                n: 6,
                units: [0x0041, 0x00E9, 0xD83D, 0xDE00, 0x000D, 0x000A],
            },
            Input::PasteEnd { units: 1 },
            Input::PasteEnd {
                units: PASTE_MAX as u32,
            },
        ] {
            let (a, b) = copy_check(i);
            assert_eq!(a, b);
            assert_eq!(Input::decode(&i.encode()), Some(i));
        }

        // ClipMark requires all bytes after kind 9 to be 0.
        let mark = Input::ClipMark.encode();
        assert_eq!(mark[0], 9);
        assert_eq!(&mark[1..], &[0u8; RECORD - 1]);
        for idx in 1..RECORD {
            let mut bad = mark;
            bad[idx] = 1;
            assert_eq!(Input::decode(&bad), None, "ClipMark byte {idx}");
        }

        // PasteBegin and PasteEnd reject 0, > PASTE_MAX, and non-zero unused bytes.
        for rec in [
            Input::PasteBegin { units: 0 }.encode(),
            Input::PasteBegin {
                units: PASTE_MAX as u32 + 1,
            }
            .encode(),
            Input::PasteBegin { units: u32::MAX }.encode(),
            Input::PasteEnd { units: 0 }.encode(),
            Input::PasteEnd {
                units: PASTE_MAX as u32 + 1,
            }
            .encode(),
            Input::PasteEnd { units: u32::MAX }.encode(),
        ] {
            assert_eq!(Input::decode(&rec), None);
        }
        for valid in [
            Input::PasteBegin { units: 5 }.encode(),
            Input::PasteEnd { units: 5 }.encode(),
        ] {
            for idx in [1, 2, 3, 8, 9, 10, 11, 12, 13, 14, 15] {
                let mut bad = valid;
                bad[idx] = 1;
                assert_eq!(Input::decode(&bad), None, "unused byte {idx}");
            }
        }

        // PasteText rejects n outside 1..=6, non-zero padding, and non-zero unused units.
        assert_eq!(
            Input::decode(
                &Input::PasteText {
                    n: 0,
                    units: [0; 6]
                }
                .encode()
            ),
            None
        );
        assert_eq!(
            Input::decode(
                &Input::PasteText {
                    n: 7,
                    units: [1, 2, 3, 4, 5, 6]
                }
                .encode()
            ),
            None
        );
        for idx in [2, 3] {
            let mut bad = Input::PasteText {
                n: 1,
                units: [b'x' as u16, 0, 0, 0, 0, 0],
            }
            .encode();
            bad[idx] = 1;
            assert_eq!(Input::decode(&bad), None, "PasteText padding byte {idx}");
        }
        for n in 1..=5u8 {
            let mut units = [0u16; 6];
            for slot in units.iter_mut().take(usize::from(n)) {
                *slot = b'a' as u16;
            }
            units[usize::from(n)] = 1;
            assert_eq!(
                Input::decode(&Input::PasteText { n, units }.encode()),
                None,
                "PasteText n={n} non-zero unused unit"
            );
        }
    }
}
