//! Pure mapping rules between the Mac and the environment: where a frame's window goes on
//! the Mac screen, which Windows pixel a point in a presented window is, and which Windows
//! virtual key a Mac key is. No AppKit here (tested on any host).

use crate::inputwire::Input;
use std::time::{Duration, Instant};

/// The Windows virtual screen on the Mac: Windows pixel = (Mac point from the main screen's
/// top-left - (`ox`, `oy`)) * `scale`. `scale` is 2 on a Retina screen shown at its pixel size
/// (1 otherwise); `ox`/`oy` are a letterbox offset in points (0 unless the virtual screen is
/// another size than the Mac's, e.g. a game's display mode shown aspect-fit); `screen_h` is the
/// main screen's height in points (Cocoa's y runs up from its bottom).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenMap {
    pub scale: f64,
    pub ox: f64,
    pub oy: f64,
    pub screen_h: f64,
}

impl ScreenMap {
    pub fn new(scale: f64, screen_h: f64) -> ScreenMap {
        ScreenMap {
            scale: if scale > 0.0 { scale } else { 1.0 },
            ox: 0.0,
            oy: 0.0,
            screen_h,
        }
    }
}

/// The Mac content rect (x, y from the bottom of the main screen, w, h, in points) for a
/// frame whose visible rect is `visible` (Windows screen pixels, left top right bottom).
pub fn mac_rect(visible: [i32; 4], m: &ScreenMap) -> (f64, f64, f64, f64) {
    let s = m.scale;
    let w = (visible[2] - visible[0]).max(1) as f64 / s;
    let h = (visible[3] - visible[1]).max(1) as f64 / s;
    (
        m.ox + visible[0] as f64 / s,
        m.screen_h - (m.oy + visible[3] as f64 / s),
        w,
        h,
    )
}

/// The inverse of [`mac_rect`]: the Windows visible rect (screen pixels) of a Mac content rect.
pub fn windows_rect(x: f64, y: f64, w: f64, h: f64, m: &ScreenMap) -> [i32; 4] {
    let s = m.scale;
    let px = |v: f64| (v * s).round().clamp(-32768.0, 32767.0) as i32;
    let left = px(x - m.ox);
    let top = px(m.screen_h - (y + h) - m.oy);
    [left, top, left + px(w).max(1), top + px(h).max(1)]
}

/// Whether a Mac window at `mac` (from [`windows_rect`]) is at another place than its frame's
/// visible rect. AppKit puts windows on whole points, so up to a point (the top is rounded
/// twice, with the height) is rounding.
pub fn apart(mac: [i32; 4], visible: [i32; 4], m: &ScreenMap) -> bool {
    let far = |a: i32, b: i32| f64::from(a.abs_diff(b)) > m.scale;
    far(mac[0], visible[0]) || far(mac[1], visible[1])
}

/// The corrections the presenter sent for one window because the Mac put it at another place than
/// Windows (`sync_back` in app.rs). One is enough when AppKit keeps a window below the menu bar.
/// A correction that is followed by another difference is a loop, whatever its cause: after
/// [`Syncs::MAX`] in a row the window stays where it is until both have agreed for
/// [`Syncs::CALM`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Syncs {
    sent: u8,
    last: Option<Instant>,
}

impl Syncs {
    pub const MAX: u8 = 2;
    pub const CALM: Duration = Duration::from_secs(1);

    /// Whether to send a correction now that the Mac window's top is at `mac_top` and its frame's
    /// at `top` (Windows pixels), `apart` or not. Never one that lifts a window's title bar over
    /// the top of the screen by more than a point's rounding: AppKit puts none there, and nobody
    /// could reach it.
    pub fn send(&mut self, apart: bool, mac_top: i32, top: i32, now: Instant) -> bool {
        if !apart {
            if self
                .last
                .is_some_and(|t| now.duration_since(t) >= Self::CALM)
            {
                *self = Self::default();
            }
            return false;
        }
        if self.sent >= Self::MAX || (mac_top < 0 && top.saturating_sub(mac_top) > 2) {
            return false;
        }
        self.sent += 1;
        self.last = Some(now);
        true
    }
}

/// Whether Windows itself gave the window another size (from `seen` to `now`) while only a move
/// to `sent` was under way: that place is out of date, and the Mac window follows Windows. Else a
/// window restored in two steps, first its place and then its size, keeps the maximized size.
pub fn resized_by_windows(sent: [i32; 4], seen: [i32; 4], now: [i32; 4]) -> bool {
    let size = |r: [i32; 4]| (r[2] - r[0], r[3] - r[1]);
    size(sent) == size(seen) && size(now) != size(seen)
}

/// The height for a screen's whole picture (`h` points) below a camera housing `top` points high
/// (0: none, the whole screen).
pub fn below_housing(h: f64, top: f64) -> f64 {
    if top > 0.0 && top < h / 4.0 {
        h - top
    } else {
        h
    }
}

/// Pixels per point, across and down, for a picture of `size` pixels to fill a view of `view`
/// points (`scale` when either has no extent).
pub fn fill(size: (u32, u32), view: (f64, f64), scale: f64) -> (f64, f64) {
    if size.0 == 0 || size.1 == 0 || !(view.0 >= 1.0 && view.1 >= 1.0) {
        return (scale, scale);
    }
    (f64::from(size.0) / view.0, f64::from(size.1) / view.1)
}

/// The window rect for a new visible rect `vis`, keeping the borders between the window rect
/// and the visible rect it had (`window`, `visible`): the parts of the window Wine does not
/// draw because the Mac draws them (title bar, frame).
pub fn window_for(vis: [i32; 4], window: [i32; 4], visible: [i32; 4]) -> [i32; 4] {
    [
        vis[0] - (visible[0] - window[0]),
        vis[1] - (visible[1] - window[1]),
        vis[2] + (window[2] - visible[2]),
        vis[3] + (window[3] - visible[3]),
    ]
}

pub const WS_CAPTION: u32 = 0x00C0_0000;
pub const WS_SYSMENU: u32 = 0x0008_0000;
pub const WS_THICKFRAME: u32 = 0x0004_0000;
pub const WS_MAXIMIZE: u32 = 0x0100_0000;
pub const WS_MINIMIZEBOX: u32 = 0x0002_0000;
pub const WS_MAXIMIZEBOX: u32 = 0x0001_0000;
pub const WS_EX_TOPMOST: u32 = 0x0000_0008;
pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
pub const WS_EX_LAYERED: u32 = 0x0008_0000;
pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;

/// What kind of Mac window a Windows top-level window becomes (as winemac decides it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A Mac title bar and frame (the window has a caption and Wine left them to the Mac:
    /// its visible rect is smaller than its window rect).
    Titled {
        close: bool,
        minimize: bool,
        zoom: bool,
        resize: bool,
    },
    /// Borderless and activatable: an app that draws its own frame (Chromium/CEF, Steam,
    /// Firefox, VSCodium), a splash screen. `resize`: it draws its own title area but left the
    /// sizing borders to Windows, outside its visible rect, so the Mac window's edges size it.
    App { resize: bool },
    /// Borderless and never key: menus, tooltips, drop-down lists, notifications.
    Popup,
}

/// Wine left the caption to the Mac: the visible rect starts lower in the window than a frame
/// alone would put it. A program that draws its own title area keeps it in its visible rect,
/// which then starts at the window's top, or a frame's width below it when maximized. The
/// smallest caption (a tool window's) is 15 pixels high, at any scale (a maximized program that
/// draws its own title area may start up to 11 pixels lower than the frame at the sides): many programs (KeePassXC, PuTTY,
/// Blender) keep a caption of 96 dpi on a high-dpi screen.
pub fn caption_cut(window: [i32; 4], visible: [i32; 4]) -> bool {
    let cut = |a: i32, b: i32| i64::from(a) - i64::from(b);
    let frame = cut(visible[0], window[0])
        .max(cut(window[2], visible[2]))
        .max(cut(window[3], visible[3]))
        .max(0);
    cut(visible[1], window[1]) - frame >= 14
}

/// The kind of window `style`/`exstyle` (and an owner) make, given its window and visible rects.
pub fn kind(style: u32, exstyle: u32, owned: bool, window: [i32; 4], visible: [i32; 4]) -> Kind {
    let framed = style & WS_CAPTION == WS_CAPTION && exstyle & WS_EX_LAYERED == 0;
    if framed && caption_cut(window, visible) {
        return Kind::Titled {
            close: style & WS_SYSMENU != 0,
            minimize: style & WS_MINIMIZEBOX != 0,
            zoom: style & WS_MAXIMIZEBOX != 0 && style & WS_THICKFRAME != 0,
            resize: style & WS_THICKFRAME != 0,
        };
    }
    let captioned = style & WS_CAPTION == WS_CAPTION;
    if exstyle & WS_EX_NOACTIVATE != 0 || (!captioned && (owned || exstyle & WS_EX_TOOLWINDOW != 0))
    {
        return Kind::Popup;
    }
    Kind::App {
        resize: framed
            && style & WS_THICKFRAME != 0
            && style & WS_MAXIMIZE == 0
            && (visible[0] > window[0] || visible[2] < window[2] || visible[3] < window[3]),
    }
}

/// The Mac window level of a guest window. Never above the floating level
/// (NSFloatingWindowLevel 3): a guest window must not cover the menu bar, the Dock or another
/// app's dialog; topmost windows (menus and tooltips included) float only while the app is
/// active, as winemac's do.
pub fn level(exstyle: u32, active: bool) -> isize {
    if active && exstyle & WS_EX_TOPMOST != 0 {
        3
    } else {
        0
    }
}

/// Whether a click at (`x`, `top`) points from the top-left of a window `w` points wide belongs to
/// the program that draws its title area, not to the Mac's sizing corner: AppKit sizes from about
/// 15 points around a corner, and SumatraPDF's close and maximize buttons are within 16 points of it.
/// The outer 4 points at the sides and 2 at the top (AppKit's straight edges) still size.
pub fn own_corner(x: f64, top: f64, w: f64) -> bool {
    let side = x.min(w - x);
    (2.0..=20.0).contains(&top) && (4.0..=20.0).contains(&side)
}

/// The frame of a window that draws its own title area and is sized by the Mac's edges: like a
/// titled window it may reach past the screen's sides and bottom, but its top row, which moves
/// it, stays below the menu bar and within reach.
pub fn clamp_top(r: (f64, f64, f64, f64), area: (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    let x = r.0.max(area.0 + 64.0 - r.2).min(area.0 + area.2 - 64.0);
    let y = r.1.max(area.1 + 32.0 - r.3).min(area.1 + area.3 - r.3);
    (x, y, r.2, r.3)
}

/// A borderless window's Mac frame `(x, y, w, h)` (points, bottom-left origin) kept inside
/// `area` (the screen's visible frame: below the menu bar, beside the Dock): no larger than
/// it, and moved in. A guest window cannot cover the menu bar or the Dock this way; a game
/// that covers the screen gets a fullscreen Space of its own instead.
pub fn clamp_into(r: (f64, f64, f64, f64), area: (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    let (ax, ay, aw, ah) = area;
    let w = r.2.min(aw).max(1.0);
    let h = r.3.min(ah).max(1.0);
    let x = r.0.min(ax + aw - w).max(ax);
    let y = r.1.min(ay + ah - h).max(ay);
    (x, y, w, h)
}

/// A borderless main window's Mac frame `(x, y, w, h)` (points, bottom-left origin) relative
/// to `area` (the screen's visible frame). A window that fits in `area` stays where Windows put
/// it, except its top stays at or below `area`'s top and at least `min(48, w)` points of its
/// width and `min(48, h)` points of its top stay inside `area`. Larger windows use
/// [`clamp_into`].
pub fn clamp_app(r: (f64, f64, f64, f64), area: (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    let (ax, ay, aw, ah) = area;
    let w = r.2.max(1.0);
    let h = r.3.max(1.0);
    if w > aw || h > ah {
        return clamp_into(r, area);
    }
    let kx = w.min(48.0);
    let ky = h.min(48.0);
    let x = r.0.min(ax + aw - kx).max(ax + kx - w);
    let y = r.1.max(ay + ky - h).min(ay + ah - h);
    (x, y, w, h)
}

/// The owner links that can become Mac child windows: `owners` maps a window to the window
/// that owns it. A window owning itself, a link on a cycle or one leading into a cycle (a
/// guest can write any owner) is dropped: AppKit must never get a child-window cycle.
pub fn acyclic_owners(
    owners: &std::collections::HashMap<u64, u64>,
) -> std::collections::HashMap<u64, u64> {
    owners
        .iter()
        .filter(|(h, o)| {
            let mut at = **o;
            // a chain longer than the table loops somewhere
            for _ in 0..=owners.len() {
                if at == **h {
                    return false;
                }
                match owners.get(&at) {
                    Some(next) => at = *next,
                    None => return true,
                }
            }
            false
        })
        .map(|(h, o)| (*h, *o))
        .collect()
}

/// A window's activation stamp (CLOCK_MONOTONIC ns, written by the guest) as the presenter
/// trusts it: one from the future (more than a second ahead of `now`) counts as never, so a
/// forged u64::MAX cannot keep its window in front for good.
pub fn sane_stamp(stamp: u64, now: u64) -> u64 {
    if stamp > now.saturating_add(1_000_000_000) {
        0
    } else {
        stamp
    }
}

/// A point in a presented view (`px`, `py` from the view's bottom-left, view `vw` x `vh`
/// points) -> the Windows screen pixel of the frame whose visible rect is `visible`.
pub fn to_windows(px: f64, py: f64, vw: f64, vh: f64, visible: [i32; 4]) -> (i32, i32) {
    let fw = (visible[2] - visible[0]).max(1) as f64;
    let fh = (visible[3] - visible[1]).max(1) as f64;
    let sx = if vw > 0.0 { fw / vw } else { 1.0 };
    let sy = if vh > 0.0 { fh / vh } else { 1.0 };
    let x = (px * sx).floor().clamp(0.0, fw - 1.0) as i32;
    let y = ((vh - py) * sy).floor().clamp(0.0, fh - 1.0) as i32;
    (visible[0] + x, visible[1] + y)
}

/// A mouse press anchored at button-down so drags and button-up follow the pointer in Mac
/// screen coordinates even when the window moves, resizes or lags behind Windows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Press {
    hwnd: u64,
    mac: (f64, f64),
    win: (i32, i32),
    scale: (f64, f64),
    buttons: u8,
}

impl Press {
    /// Start or extend a press on `hwnd` for `button` (`0..=2`), anchoring Mac screen point
    /// `mac` (points, y down) to Windows screen pixel `win` at `scale` (Windows pixels per Mac
    /// point). Keeps `prev`'s anchor if it is for the same `hwnd` and `button` is not already
    /// held; otherwise starts a fresh press (a lost button-up never leaves an old anchor).
    pub fn down(
        prev: Option<Press>,
        hwnd: u64,
        button: u8,
        mac: (f64, f64),
        win: (i32, i32),
        scale: (f64, f64),
    ) -> Press {
        let bit = 1u8.checked_shl(u32::from(button)).unwrap_or(0);
        if let Some(mut p) = prev
            && p.hwnd == hwnd
            && bit != 0
            && p.buttons & bit == 0
        {
            p.buttons |= bit;
            return p;
        }
        Press {
            hwnd,
            mac,
            win,
            scale,
            buttons: bit,
        }
    }

    /// The window this press is anchored to.
    pub fn hwnd(&self) -> u64 {
        self.hwnd
    }

    /// Windows screen pixel for Mac screen point `mac` (points, y down), clamped to
    /// `-32768..=32767`; NaN returns the anchor's Windows pixel.
    pub fn at(&self, mac: (f64, f64)) -> (i32, i32) {
        let axis = |w: i32, a: f64, b: f64, s: f64| {
            let d = (b - a) * s;
            if d.is_nan() {
                return w.clamp(-32768, 32767);
            }
            (f64::from(w) + d.round()).clamp(-32768.0, 32767.0) as i32
        };
        (
            axis(self.win.0, self.mac.0, mac.0, self.scale.0),
            axis(self.win.1, self.mac.1, mac.1, self.scale.1),
        )
    }

    /// Release `button` (`0..=2`); returns `None` once no button remains down.
    pub fn up(mut self, button: u8) -> Option<Press> {
        let bit = 1u8.checked_shl(u32::from(button)).unwrap_or(0);
        self.buttons &= !bit;
        (self.buttons != 0).then_some(self)
    }
}

/// Mac virtual key codes (Carbon `kVK_*`) of keys that type no text -> Windows VK and
/// whether the key is an "extended" key. Text keys go as Unicode instead.
pub fn special_vk(mac: u16) -> Option<(u16, bool)> {
    Some(match mac {
        36 | 76 => (0x0D, mac == 76), // Return, keypad Enter
        48 => (0x09, false),          // Tab
        51 => (0x08, false),          // Delete (backspace)
        53 => (0x1B, false),          // Escape
        117 => (0x2E, true),          // Forward delete
        123 => (0x25, true),          // Left
        124 => (0x27, true),          // Right
        125 => (0x28, true),          // Down
        126 => (0x26, true),          // Up
        115 => (0x24, true),          // Home
        119 => (0x23, true),          // End
        116 => (0x21, true),          // Page up
        121 => (0x22, true),          // Page down
        122 => (0x70, false),         // F1
        120 => (0x71, false),         // F2
        99 => (0x72, false),          // F3
        118 => (0x73, false),         // F4
        96 => (0x74, false),          // F5
        97 => (0x75, false),          // F6
        98 => (0x76, false),          // F7
        100 => (0x77, false),         // F8
        101 => (0x78, false),         // F9
        109 => (0x79, false),         // F10
        103 => (0x7A, false),         // F11
        111 => (0x7B, false),         // F12
        _ => return None,
    })
}

/// The Windows VK at a Mac key position (Carbon `kVK_ANSI_*`: the US layout's letters, digits,
/// punctuation and space), for keys pressed with Control, Command or Option, which go to Windows
/// as keys (its shortcuts and accelerators), not as text.
pub fn ansi_vk(mac: u16) -> Option<u16> {
    const LETTERS: [(u16, u8); 26] = [
        (0, b'A'),
        (11, b'B'),
        (8, b'C'),
        (2, b'D'),
        (14, b'E'),
        (3, b'F'),
        (5, b'G'),
        (4, b'H'),
        (34, b'I'),
        (38, b'J'),
        (40, b'K'),
        (37, b'L'),
        (46, b'M'),
        (45, b'N'),
        (31, b'O'),
        (35, b'P'),
        (12, b'Q'),
        (15, b'R'),
        (1, b'S'),
        (17, b'T'),
        (32, b'U'),
        (9, b'V'),
        (13, b'W'),
        (7, b'X'),
        (16, b'Y'),
        (6, b'Z'),
    ];
    if let Some((_, c)) = LETTERS.iter().find(|(k, _)| *k == mac) {
        return Some(u16::from(*c));
    }
    Some(match mac {
        29 => 0x30, // 0
        18 => 0x31,
        19 => 0x32,
        20 => 0x33,
        21 => 0x34,
        23 => 0x35,
        22 => 0x36,
        26 => 0x37,
        28 => 0x38,
        25 => 0x39,
        49 => 0x20, // space
        41 => 0xBA, // ;
        24 => 0xBB, // =
        43 => 0xBC, // ,
        27 => 0xBD, // -
        47 => 0xBE, // .
        44 => 0xBF, // /
        50 => 0xC0, // `
        33 => 0xDB, // [
        42 => 0xDC, // \
        30 => 0xDD, // ]
        39 => 0xDE, // '
        _ => return None,
    })
}

pub const VK_SHIFT: u16 = 0x10;
pub const VK_CONTROL: u16 = 0x11;
pub const VK_MENU: u16 = 0x12;

/// Which Windows modifier keys are down for Mac modifier flags (shift, control or command,
/// option): Command is Windows' Ctrl (Cmd-C copies), Option its Alt.
pub fn modifiers(shift: bool, control: bool, command: bool, option: bool) -> [(u16, bool); 3] {
    [
        (VK_SHIFT, shift),
        (VK_CONTROL, control || command),
        (VK_MENU, option),
    ]
}

/// A key no program knows. Pressed before Alt goes up, so that Windows does not take Alt for
/// pressed and released alone, which opens the menu.
pub const VK_UNASSIGNED: u16 = 0xE8;

/// The Mac's Backspace, Escape and Space (Carbon `kVK_Delete`, `kVK_Escape`, `kVK_Space`).
const MAC_BACKSPACE: u16 = 51;
const MAC_ESCAPE: u16 = 53;
const MAC_SPACE: u16 = 49;

/// The signs a Mac keyboard makes with Option (Option+2 is @ on a Spanish one).
const SIGNS: [char; 10] = ['@', '#', '[', ']', '{', '}', '\\', '|', '~', '€'];

/// The letters a Polish Mac keyboard makes with Option, each with its key (Carbon `kVK_ANSI_*`: A, C,
/// E, L, N, O, S, X, Z). By key, because Option+F makes ń there too and is the File menu.
const POLISH: [(u16, char); 9] = [
    (0, 'ą'),
    (8, 'ć'),
    (14, 'ę'),
    (37, 'ł'),
    (45, 'ń'),
    (31, 'ó'),
    (1, 'ś'),
    (7, 'ź'),
    (6, 'ż'),
];

/// Whether what key `mac` typed with Option is text for Windows.
fn made_with_option(mac: u16, text: &str) -> bool {
    let last = text.chars().next_back();
    last.is_some_and(|c| {
        SIGNS.contains(&c)
            || POLISH
                .iter()
                .any(|&(key, letter)| key == mac && c.to_lowercase().eq([letter]))
    })
}

/// The Mac's modifier keys.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Mods {
    pub shift: bool,
    pub control: bool,
    pub command: bool,
    pub option: bool,
    pub caps: bool,
}

/// A key going down or up on the Mac. `text` is what macOS says it types by itself: nothing for
/// an accent key, and the plain letter after one.
#[derive(Debug, Clone, Copy)]
pub struct KeyEvent<'a> {
    pub mac: u16,
    pub down: bool,
    pub repeat: bool,
    pub mods: Mods,
    pub text: &'a str,
}

/// The Mac's current keyboard layout.
pub trait Layout {
    /// Which layout it is.
    fn id(&self) -> usize;
    /// What key `mac` types with the modifiers `mods` (all but Control) after the accent
    /// `accent` (0: none), and the accent that waits for the next key then (0: none).
    fn press(&self, mac: u16, mods: Mods, accent: u32) -> (String, u32);
}

/// The person's keyboard as Windows sees it.
///
/// Signs and Polish letters made with Option go to Windows as text with Alt up; every other key with
/// Option is Alt and that key. An accent key waits for the next key, and the two go as the text macOS makes of
/// them.
#[derive(Debug, Default)]
pub struct Keyboard {
    /// `VMMATE_PRESENT_OPTION_SIGNS`.
    signs: bool,
    /// `VMMATE_PRESENT_ACCENTS`.
    accents: bool,
    /// `VMMATE_PRESENT_KEY_LAYOUT`.
    letters: bool,
    /// `VMMATE_PRESENT_REAL_KEYS`.
    real: bool,
    /// The keys still held in Windows, but for the special ones: Mac key, Windows key. Each goes up
    /// as the key it went down as, whatever the modifiers and the layout are by then.
    keys: Vec<(u16, u16)>,
    /// Command is down.
    command: bool,
    /// The modifier keys (Shift, Ctrl, Alt) held in Windows.
    held: [bool; 3],
    /// Alt stays up in Windows until the person lets go of Option or presses another key with it.
    alt_up: bool,
    /// The Mac keys whose last press went as text here (a bit per key code): their release sends
    /// nothing.
    sent: u128,
    /// The accent typed last, waiting for its letter, and its layout.
    accent: Option<(u32, usize)>,
}

impl Keyboard {
    pub fn new(signs: bool, accents: bool, letters: bool, real: bool) -> Keyboard {
        Keyboard {
            signs,
            accents,
            letters,
            real,
            ..Keyboard::default()
        }
    }

    fn bit(mac: u16) -> u128 {
        1u128.checked_shl(u32::from(mac)).unwrap_or(0)
    }

    /// Bring Windows' modifier keys to the Mac's: a down or up record for each that changed.
    /// macOS reports no key going up while Command is down, so those keys go up with Command.
    pub fn modifiers(&mut self, m: Mods, out: &mut Vec<Input>) {
        if std::mem::replace(&mut self.command, m.command) && !m.command {
            self.release_keys(out);
        }
        self.alt_up &= m.option;
        let alt = m.option && !self.alt_up;
        if m.option && !alt && self.held[2] {
            no_menu(out);
        }
        let want = modifiers(m.shift, m.control, m.command, alt);
        for (held, (vk, down)) in self.held.iter_mut().zip(want) {
            if *held != down {
                out.push(key(vk, down));
                *held = down;
            }
        }
    }

    /// A click elsewhere: no accent waits any more.
    pub fn forget_accent(&mut self) {
        self.accent = None;
    }

    /// The window lost the keyboard: the keys' up events go elsewhere, so Windows must not keep
    /// Ctrl down, and no accent waits any more. Option going up in another window opens no menu
    /// in this one.
    pub fn leave(&mut self, out: &mut Vec<Input>) {
        self.accent = None;
        self.release_keys(out);
        if self.signs && self.held[2] {
            no_menu(out);
        }
        self.modifiers(Mods::default(), out);
    }

    fn release_keys(&mut self, out: &mut Vec<Input>) {
        out.extend(self.keys.drain(..).map(|(_, vk)| key(vk, false)));
    }

    /// Key `mac` went up: the Windows key to release, if it holds one.
    fn release_key(&mut self, mac: u16) -> Option<u16> {
        let i = self.keys.iter().position(|s| s.0 == mac)?;
        Some(self.keys.remove(i).1)
    }

    /// The records for a key: a sign made with Option and an accented letter as text;
    /// navigation/editing keys as virtual keys; with Control, Command or Option held the key
    /// itself (Windows' shortcuts and accelerators, with the modifiers already down), and a key
    /// already held stays that key; a plain letter, digit or Space as its key ([`typed_vk`]);
    /// everything else as the text it types (UTF-16 units: any layout).
    pub fn key(&mut self, e: &KeyEvent, layout: &dyn Layout, out: &mut Vec<Input>) {
        let bit = Self::bit(e.mac);
        let shortcut = e.mods.control || e.mods.command;
        if self.real
            && e.down
            && e.repeat
            && (shortcut || e.mods.option)
            && let Some((_, vk)) = self.keys.iter().find(|k| k.0 == e.mac).copied()
        {
            self.alt_up = false;
            self.modifiers(e.mods, out);
            out.push(key(vk, true));
            return;
        }
        if e.down {
            let made = self.made(e, layout, out);
            self.sent &= !bit;
            if let Some(text) = made {
                if self.real {
                    out.extend(self.release_key(e.mac).map(|vk| key(vk, false)));
                }
                self.sent |= bit;
                self.modifiers(e.mods, out);
                type_text(&text, out);
                return;
            }
        } else if self.sent & bit != 0 {
            self.sent &= !bit;
            self.modifiers(e.mods, out);
            return;
        }
        self.modifiers(e.mods, out);
        if !e.down
            && let Some(vk) = self.release_key(e.mac)
        {
            out.push(key(vk, false));
            return;
        }
        if let Some((vk, extended)) = special_vk(e.mac) {
            out.push(Input::Key {
                vk,
                down: e.down,
                extended,
            });
            return;
        }
        if self.letters && shortcut {
            if e.down
                && let Some(vk) = letter_vk(e.mac, layout).or_else(|| ansi_vk(e.mac))
            {
                self.press(e.mac, vk, out);
                return;
            }
        } else if (shortcut || e.mods.option)
            && let Some(vk) = ansi_vk(e.mac)
        {
            if self.real && e.down {
                self.press(e.mac, vk, out);
            } else {
                out.push(key(vk, e.down));
            }
            return;
        }
        if !e.down {
            return;
        }
        if self.real {
            if !shortcut
                && !e.mods.option
                && let Some(vk) = typed_vk(e.mac, e.text, e.mods.shift)
            {
                self.press(e.mac, vk, out);
                return;
            }
            out.extend(self.release_key(e.mac).map(|vk| key(vk, false)));
        }
        type_text(e.text, out);
    }

    /// Key `mac` goes down in Windows as `vk`; another key it still held goes up first.
    fn press(&mut self, mac: u16, vk: u16, out: &mut Vec<Input>) {
        let old = self.release_key(mac);
        out.extend(old.filter(|o| *o != vk).map(|o| key(o, false)));
        self.keys.push((mac, vk));
        out.push(key(vk, true));
    }

    /// The text of a key press that is a sign made with Option, an accent (nothing yet) or the
    /// key after one. None: every other key; it goes as it always did, and no accent waits
    /// (Return, Tab and the arrows type it first, as on the Mac).
    fn made(&mut self, e: &KeyEvent, layout: &dyn Layout, out: &mut Vec<Input>) -> Option<String> {
        let held = std::mem::take(&mut self.alt_up) && e.mods.option;
        let waiting = self.accent.take();
        if e.mods.control || e.mods.command {
            return None;
        }
        if e.repeat && waiting.is_some() && self.sent & Self::bit(e.mac) != 0 {
            self.accent = waiting;
            self.alt_up = held;
            return Some(String::new());
        }
        let accent = waiting.filter(|w| w.1 == layout.id()).map_or(0, |w| w.0);
        if accent != 0 && e.mac == MAC_BACKSPACE && !e.mods.option {
            return Some(String::new());
        }
        if special_vk(e.mac).is_some() {
            if accent != 0 && !e.mods.option && e.mac != MAC_ESCAPE {
                type_text(&layout.press(MAC_SPACE, Mods::default(), accent).0, out);
            }
            return None;
        }
        let (typed, next) = if self.accents && (accent != 0 || e.text.is_empty()) {
            layout.press(e.mac, e.mods, accent)
        } else {
            (String::new(), 0)
        };
        if next != 0 && e.text.is_empty() {
            if e.mods.option && !(self.signs && only_with_option(next, layout)) {
                return None;
            }
            self.accent = Some((next, layout.id()));
            self.alt_up = e.mods.option;
            return Some(typed);
        }
        let text = if accent != 0 && !typed.is_empty() {
            typed
        } else {
            e.text.to_string()
        };
        if e.mods.option {
            let sign = self.signs && (made_with_option(e.mac, &text) || (held && accent != 0));
            self.alt_up = sign;
            return sign.then_some(text);
        }
        (accent != 0).then_some(text)
    }
}

/// The Windows key of a plain letter, digit or Space, `text`, which key `mac` typed with Shift as in
/// `shift`: programs and games then see it held. Windows has a US keyboard, so only where that one
/// makes the same character with the same Shift state. None: it goes as text (signs, ñ, a capital
/// from Caps Lock, the number pad).
fn typed_vk(mac: u16, text: &str, shift: bool) -> Option<u16> {
    // Carbon `kVK_ANSI_KeypadDecimal` to `kVK_ANSI_Keypad9`
    if (65..=92).contains(&mac) {
        return None;
    }
    match text.as_bytes() {
        [b' '] => Some(0x20),
        [c @ b'0'..=b'9'] if !shift => Some(u16::from(*c)),
        [c @ b'a'..=b'z'] if !shift => Some(u16::from(c.to_ascii_uppercase())),
        [c @ b'A'..=b'Z'] if shift => Some(u16::from(*c)),
        _ => None,
    }
}

/// The Windows key of the Latin letter on a Mac key, as the layout gives it with Command (a
/// Russian one gives Latin letters then). None for every other key: it goes by its position.
fn letter_vk(mac: u16, layout: &dyn Layout) -> Option<u16> {
    let command = Mods {
        command: true,
        ..Mods::default()
    };
    match layout.press(mac, command, 0).0.as_bytes() {
        [c] if c.is_ascii_alphabetic() => Some(c.to_ascii_uppercase().into()),
        _ => None,
    }
}

/// Whether the accent `accent` alone is ~ and the layout makes ~ only with Option, as a Spanish,
/// French or German one. Every other accent made with Option stays Alt and the key: on a US
/// keyboard they are Alt+E, Alt+N and so on.
fn only_with_option(accent: u32, layout: &dyn Layout) -> bool {
    let none = Mods::default();
    let alone = |a: u32| layout.press(MAC_SPACE, none, a).0;
    let sign = alone(accent);
    if sign != "~" {
        return false;
    }
    !(0..=MAC_SPACE + 1).any(|mac| {
        [false, true].into_iter().any(|shift| {
            let (text, next) = layout.press(mac, Mods { shift, ..none }, 0);
            text == sign || (next != 0 && alone(next) == sign)
        })
    })
}

/// Before Alt goes up: Windows then does not take it for pressed and released alone.
fn no_menu(out: &mut Vec<Input>) {
    for down in [true, false] {
        out.push(key(VK_UNASSIGNED, down));
    }
}

fn key(vk: u16, down: bool) -> Input {
    Input::Key {
        vk,
        down,
        extended: false,
    }
}

fn type_text(text: &str, out: &mut Vec<Input>) {
    for unit in text.encode_utf16().filter(|u| *u >= 0x20 && *u != 0x7f) {
        out.push(Input::Char { unit });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS_POPUP: u32 = 0x8000_0000;

    #[test]
    fn rects_and_points() {
        // A 700x440 window at (505, 321) on a 982-point-high main screen.
        let vis = [505, 321, 1205, 761];
        let m1 = ScreenMap::new(1.0, 982.0);
        assert_eq!(mac_rect(vis, &m1), (505.0, 221.0, 700.0, 440.0));
        assert_eq!(windows_rect(505.0, 221.0, 700.0, 440.0, &m1), vis);
        // Retina: 2 pixels per point
        let m2 = ScreenMap::new(2.0, 982.0);
        let r = [1010, 642, 2410, 1522];
        assert_eq!(mac_rect(r, &m2), (505.0, 221.0, 700.0, 440.0));
        assert_eq!(windows_rect(505.0, 221.0, 700.0, 440.0, &m2), r);
        // a letterboxed virtual screen: 100 points in, 20 down
        let lb = ScreenMap {
            ox: 100.0,
            oy: 20.0,
            ..m2
        };
        assert_eq!(mac_rect(r, &lb), (605.0, 201.0, 700.0, 440.0));
        assert_eq!(windows_rect(605.0, 201.0, 700.0, 440.0, &lb), r);
        // The view's top-left point is the window's top-left pixel; bottom-right likewise.
        assert_eq!(to_windows(0.0, 440.0, 700.0, 440.0, vis), (505, 321));
        assert_eq!(to_windows(699.9, 0.1, 700.0, 440.0, vis), (1204, 760));
        // Clamped inside, scaled when the view is resized.
        assert_eq!(to_windows(-5.0, 900.0, 700.0, 440.0, vis), (505, 321));
        assert_eq!(to_windows(350.0, 110.0, 350.0, 220.0, vis), (1204, 541));
    }

    #[test]
    fn window_rects_keep_their_borders() {
        // caption 31 px and 8 px frame stripped: the window moves and grows with its client
        let window = [100, 100, 900, 700];
        let visible = [108, 131, 892, 692];
        assert_eq!(
            window_for([208, 231, 1092, 892], window, visible),
            [200, 200, 1100, 900]
        );
        assert_eq!(window_for(visible, window, visible), window);
    }

    #[test]
    fn window_kinds() {
        let w = [0, 0, 800, 600];
        let v = [8, 31, 792, 592];
        let overlapped = 0x00CF_0000; // WS_OVERLAPPEDWINDOW
        assert_eq!(
            kind(overlapped, 0, false, w, v),
            Kind::Titled {
                close: true,
                minimize: true,
                zoom: true,
                resize: true
            }
        );
        // a dialog: caption and system menu only
        assert_eq!(
            kind(WS_POPUP | WS_CAPTION | WS_SYSMENU, 0, true, w, v),
            Kind::Titled {
                close: true,
                minimize: false,
                zoom: false,
                resize: false
            }
        );
        // Chromium's frame: caption style, but the app took the whole window as client area
        assert_eq!(
            kind(overlapped, 0, false, w, w),
            Kind::App { resize: false }
        );
        // Steam's main window: an unowned popup
        assert_eq!(
            kind(WS_POPUP | WS_THICKFRAME, 0, false, w, w),
            Kind::App { resize: false }
        );
        // a menu, a tooltip, a notification
        assert_eq!(kind(WS_POPUP, 0, true, w, w), Kind::Popup);
        assert_eq!(
            kind(WS_POPUP, WS_EX_TOOLWINDOW | WS_EX_TOPMOST, false, w, w),
            Kind::Popup
        );
        assert_eq!(
            kind(overlapped, WS_EX_NOACTIVATE, false, w, v),
            Kind::Titled {
                close: true,
                minimize: true,
                zoom: true,
                resize: true
            }
        );
        assert_eq!(kind(WS_POPUP, WS_EX_NOACTIVATE, false, w, w), Kind::Popup);
        // layered windows draw their own shape: never a Mac title bar
        assert_eq!(
            kind(overlapped, WS_EX_LAYERED, false, w, v),
            Kind::App { resize: false }
        );
        // never above floating (3): not over the menu bar, the Dock or another app's dialog
        assert_eq!(level(WS_EX_TOPMOST, true), 3);
        assert_eq!(level(0, true), 0);
        // an inactive app's topmost windows do not float over other apps
        assert_eq!(level(WS_EX_TOPMOST, false), 0);
    }

    #[test]
    fn programs_that_draw_their_own_title_area() {
        const OVERLAPPED: u32 = 0x00CF_0000;
        // (window, visible) at 96, 144 and 192 dpi; `f`: frame, `c`: caption with frame
        for (f, c) in [(8, 31), (11, 45), (16, 62), (5, 31), (4, 30)] {
            let k = |w, v| kind(OVERLAPPED, 0, false, w, v);
            let w = [100, 100, 1500, 1100];
            let normal = [100 + f, 100 + c, 1500 - f, 1100 - f];
            assert!(matches!(k(w, normal), Kind::Titled { resize: true, .. }));
            // Firefox, Thunderbird, VSCodium: the client starts at the window's top
            let own = [100 + f, 100, 1500 - f, 1100 - f];
            assert_eq!(k(w, own), Kind::App { resize: true });
            assert_eq!(
                k(w, [own[0], 101, own[2], own[3]]),
                Kind::App { resize: true }
            );
            // maximized: the window reaches a frame's width past the work area on each side
            let max = [-f, -f, 1920 + f, 1040 + f];
            assert!(matches!(k(max, [0, 0, 1920, 1040]), Kind::App { .. }));
            assert!(matches!(
                k(max, [0, c - f, 1920, 1040]),
                Kind::Titled { .. }
            ));
            // the client is the whole window: the program sizes it itself
            assert_eq!(k(w, w), Kind::App { resize: false });
        }
        // a tool window's small caption is still the Mac's
        assert!(matches!(
            kind(
                OVERLAPPED & !WS_THICKFRAME,
                WS_EX_TOOLWINDOW,
                true,
                [0, 0, 200, 300],
                [3, 19, 197, 297]
            ),
            Kind::Titled { .. }
        ));
        // the same caption of 96 dpi in a window on a high-dpi screen
        assert!(caption_cut([0, 0, 400, 600], [3, 22, 397, 597]));
        // a dialog that takes over its title area has no sizing border
        assert_eq!(
            kind(
                OVERLAPPED & !WS_THICKFRAME,
                0,
                true,
                [0, 0, 400, 300],
                [3, 0, 397, 297]
            ),
            Kind::App { resize: false }
        );
        // SumatraPDF's close, maximize and minimize buttons; the edges still size
        for from_right in [4.5, 12.5, 20.0] {
            assert!(own_corner(780.0 - from_right, 6.0, 780.0));
        }
        assert!(own_corner(10.0, 10.0, 780.0));
        assert!(!own_corner(778.0, 6.0, 780.0));
        assert!(!own_corner(770.0, 1.0, 780.0));
        assert!(!own_corner(770.0, 600.0, 780.0));
        assert!(!own_corner(400.0, 6.0, 780.0));
        // maximized: nothing to size, and an inset of 16 pixels is no caption
        let max = [-16, -16, 3440, 2110];
        let style = OVERLAPPED | WS_MAXIMIZE;
        assert_eq!(
            kind(style, 0, false, max, [-11, 0, 3435, 2105]),
            Kind::App { resize: false }
        );
        // only the top is kept: the program sizes the window itself
        assert_eq!(
            kind(OVERLAPPED, 0, false, [0, 0, 900, 700], [0, 1, 900, 700]),
            Kind::App { resize: false }
        );
        // a visible rect past the window has no caption
        assert!(!caption_cut([100, 100, 500, 500], [80, 90, 520, 520]));
        // its top row stays below the menu bar; the sides and bottom may leave the screen
        let area = (0.0, 80.0, 1512.0, 862.0);
        assert_eq!(
            clamp_top((1400.0, -200.0, 800.0, 600.0), area),
            (1400.0, -200.0, 800.0, 600.0)
        );
        assert_eq!(
            clamp_top((10.0, 500.0, 800.0, 600.0), area),
            (10.0, 342.0, 800.0, 600.0)
        );
        // a place on a screen that is gone: brought within reach
        assert_eq!(
            clamp_top((2000.0, -900.0, 800.0, 600.0), area),
            (1448.0, -488.0, 800.0, 600.0)
        );
        assert_eq!(clamp_top((-3000.0, 0.0, 800.0, 600.0), area).0, -736.0);
    }

    #[test]
    fn borderless_windows_stay_inside_the_visible_frame() {
        let area = (0.0, 80.0, 1512.0, 862.0); // Dock below, menu bar above
        // a screen-covering window shrinks to the area
        assert_eq!(clamp_into((0.0, 0.0, 1512.0, 982.0), area), area);
        // a menu over the menu bar moves down into the area, keeping its size
        assert_eq!(
            clamp_into((100.0, 900.0, 200.0, 300.0), area),
            (100.0, 642.0, 200.0, 300.0)
        );
        // inside: unchanged
        assert_eq!(
            clamp_into((10.0, 100.0, 50.0, 50.0), area),
            (10.0, 100.0, 50.0, 50.0)
        );
        // far off screen: pulled in
        assert_eq!(
            clamp_into((-5000.0, -5000.0, 10.0, 10.0), area),
            (0.0, 80.0, 10.0, 10.0)
        );
    }

    #[test]
    fn app_windows_can_hang_off_edges_but_stay_reachable() {
        let area = (0.0, 80.0, 1512.0, 862.0); // Dock below, menu bar above (top 942)
        // partly off left, right or bottom: untouched
        assert_eq!(
            clamp_app((-100.0, 200.0, 400.0, 300.0), area),
            (-100.0, 200.0, 400.0, 300.0)
        );
        assert_eq!(
            clamp_app((1300.0, 200.0, 400.0, 300.0), area),
            (1300.0, 200.0, 400.0, 300.0)
        );
        assert_eq!(
            clamp_app((200.0, -50.0, 400.0, 300.0), area),
            (200.0, -50.0, 400.0, 300.0)
        );
        // top above the menu bar: pushed below it
        assert_eq!(
            clamp_app((200.0, 700.0, 400.0, 300.0), area),
            (200.0, 642.0, 400.0, 300.0)
        );
        // far off left, right or bottom: 48 points kept inside
        assert_eq!(
            clamp_app((-500.0, 200.0, 400.0, 300.0), area),
            (-352.0, 200.0, 400.0, 300.0)
        );
        assert_eq!(
            clamp_app((1500.0, 200.0, 400.0, 300.0), area),
            (1464.0, 200.0, 400.0, 300.0)
        );
        assert_eq!(
            clamp_app((200.0, -400.0, 400.0, 300.0), area),
            (200.0, -172.0, 400.0, 300.0)
        );
        // narrower/shorter than 48 points: whole side kept inside
        assert_eq!(
            clamp_app((-50.0, 10.0, 30.0, 20.0), area),
            (0.0, 80.0, 30.0, 20.0)
        );
        assert_eq!(
            clamp_app((1600.0, 1000.0, 30.0, 20.0), area),
            (1482.0, 922.0, 30.0, 20.0)
        );
        // larger than the area on either axis: same as clamp_into
        for big in [
            (-100.0, 200.0, 1600.0, 300.0),
            (100.0, -50.0, 400.0, 900.0),
            (0.0, 0.0, 1512.0, 982.0),
        ] {
            assert_eq!(clamp_app(big, area), clamp_into(big, area));
        }
    }

    #[test]
    fn up_to_a_point_is_not_apart() {
        let m = ScreenMap::new(2.0, 1112.0);
        let vis = [107, 1451, 1909, 2079];
        assert!(!apart([106, 1450, 1908, 2078], vis, &m));
        assert!(!apart([108, 1452, 1910, 2080], vis, &m));
        assert!(!apart([106, 1449, 1908, 2077], vis, &m));
        assert!(apart([104, 1451, 1906, 2079], vis, &m));
        assert!(apart([107, 1448, 1909, 2076], vis, &m));
        assert!(!apart(vis, vis, &m));
        assert!(apart(
            [105, 1451, 1907, 2079],
            vis,
            &ScreenMap::new(1.0, 1112.0)
        ));
    }

    /// DDNet and Woof out of fullscreen: a Mac window that always answered a title bar higher than
    /// asked moved its Windows window up without end. No difference, size or direction may.
    #[test]
    fn a_correction_never_becomes_a_loop() {
        let m = ScreenMap::new(2.0, 1107.0);
        let t0 = Instant::now();
        for off in [-5000, -64, -3, 3, 64, 5000] {
            let (mut s, mut top) = (Syncs::default(), 747);
            for i in 0..1000u32 {
                let mac = top + off;
                let now = t0 + Duration::from_millis(100) * i;
                if s.send(apart([0, mac, 9, 9], [0, top, 9, 9], &m), mac, top, now) {
                    top = mac;
                }
            }
            assert!((top - 747).abs() <= i32::abs(off) * i32::from(Syncs::MAX));
            assert!(top >= 0, "{off}: out of reach at {top}");
        }
    }

    #[test]
    fn one_correction_puts_a_window_below_the_menu_bar_each_time() {
        let (mut s, mut now) = (Syncs::default(), Instant::now());
        for _ in 0..5 {
            // Windows put it at 0, AppKit at 142
            assert!(s.send(true, 142, 0, now));
            assert!(!s.send(false, 142, 142, now + Duration::from_millis(100)));
            now += Duration::from_secs(2);
            assert!(!s.send(false, 142, 142, now));
        }
        // a window above the screen may come down, never go further up
        assert!(s.send(true, -10, -90, now));
        assert!(!Syncs::default().send(true, -90, -10, now));
        // on a display above the main one: moved sideways, the top only rounded
        assert!(Syncs::default().send(true, -400, -399, now));
    }

    #[test]
    fn a_restore_in_two_steps_is_not_held_up_by_a_correction() {
        // VLC 3: restored to its place with the maximized size first, which the Mac moves below the
        // menu bar; the correction for that is under way when the size follows
        let big = [1110, 662, 4530, 2692];
        let sent = [1110, 132, 4530, 2162];
        let small = [1110, 662, 2390, 1524];
        assert!(resized_by_windows(sent, big, small));
        // a drag's older places, and a move without a new size
        assert!(!resized_by_windows(sent, big, [1110, 400, 4530, 2430]));
        assert!(!resized_by_windows(sent, big, big));
        // the person's own resize: Windows is still on its way to it
        assert!(!resized_by_windows(
            [0, 0, 900, 700],
            [0, 0, 500, 400],
            [0, 0, 700, 600]
        ));
        assert!(!resized_by_windows(
            [0, 0, 900, 700],
            [0, 0, 500, 400],
            [0, 0, 500, 400]
        ));
    }

    #[test]
    fn a_fullscreen_picture_is_whole_below_a_camera_housing() {
        for none in [0.0, -1.0, f64::NAN, 2000.0] {
            assert_eq!(below_housing(1107.0, none), 1107.0);
        }
        let (w, h) = (1710.0, below_housing(1107.0, 34.0));
        assert_eq!(h, 1073.0);
        // the corners of the picture are the corners of the Windows screen
        let screen = [0, 0, 3420, 2214];
        assert_eq!(to_windows(0.0, h, w, h, screen), (0, 0));
        assert_eq!(to_windows(w - 0.1, 0.1, w, h, screen), (3419, 2213));
        // a picture drawn straight into the window ends where the view does
        let (sx, sy) = fill((3420, 2214), (w, h), 2.0);
        assert_eq!((3420.0 / sx, 2214.0 / sy), (w, h));
        assert_eq!(fill((3420, 2214), (w, 1107.0), 1.0), (2.0, 2.0));
        for (size, view) in [
            ((0, 9), (9.0, 9.0)),
            ((9, 0), (9.0, 9.0)),
            ((9, 9), (0.0, 9.0)),
            ((9, 9), (9.0, f64::NAN)),
        ] {
            assert_eq!(fill(size, view, 2.0), (2.0, 2.0));
        }
    }

    #[test]
    fn press_anchors_drag_and_release() {
        // Runaway: window starts at [100, 100, 500, 400], press at mac (200, 150) -> win (200, 150).
        // The window moves by 100 while the pointer moves 10: Press::at still follows the pointer.
        let p = Press::down(None, 1, 0, (200.0, 150.0), (200, 150), (1.0, 1.0));
        assert_eq!(p.hwnd(), 1);
        let moved_vis = [200, 200, 600, 500];
        assert_ne!(
            to_windows(110.0, 140.0, 400.0, 300.0, moved_vis),
            (210, 160)
        );
        assert_eq!(p.at((210.0, 160.0)), (210, 160));

        // Outside the window on every side (left, right, above, below, negative).
        assert_eq!(p.at((50.0, 150.0)), (50, 150));
        assert_eq!(p.at((650.0, 150.0)), (650, 150));
        assert_eq!(p.at((200.0, 20.0)), (200, 20));
        assert_eq!(p.at((200.0, 550.0)), (200, 550));
        assert_eq!(p.at((-30.0, -20.0)), (-30, -20));

        // Second button keeps the anchor; releasing one keeps it, releasing both clears it.
        let p2 = Press::down(Some(p), 1, 1, (250.0, 190.0), (999, 999), (2.0, 2.0));
        assert_eq!(p2.at((210.0, 160.0)), (210, 160));
        let p_rem = p2.up(0).expect("button 1 still down");
        assert_eq!(p_rem.at((210.0, 160.0)), (210, 160));
        assert_eq!(p_rem.up(1), None);

        // Same button pressed again (lost button-up) re-anchors.
        let p_again = Press::down(Some(p), 1, 0, (300.0, 200.0), (400, 300), (1.0, 1.0));
        assert_eq!(p_again.at((310.0, 215.0)), (410, 315));

        // Another hwnd re-anchors.
        let p_other = Press::down(Some(p), 2, 1, (300.0, 200.0), (50, 60), (1.0, 1.0));
        assert_eq!(p_other.hwnd(), 2);
        assert_eq!(p_other.at((310.0, 220.0)), (60, 80));

        // Scale 2 (Retina).
        let ps2 = Press::down(None, 3, 0, (100.0, 200.0), (200, 400), (2.0, 2.0));
        assert_eq!(ps2.at((110.5, 190.25)), (221, 380));
        assert_eq!(ps2.at((99.7, 200.3)), (199, 401));

        // Clamping without overflow, and NaN returns win.
        assert_eq!(p.at((1e12, -1e12)), (32767, -32768));
        assert_eq!(p.at((f64::INFINITY, f64::NEG_INFINITY)), (32767, -32768));
        let extreme = Press::down(None, 4, 0, (0.0, 0.0), (i32::MAX, i32::MIN), (1.0, 1.0));
        assert_eq!(extreme.at((10.0, -10.0)), (32767, -32768));
        assert_eq!(p.at((f64::NAN, f64::NAN)), (200, 150));
        assert_eq!(p.at((f64::NAN, 160.0)), (200, 160));
        assert_eq!(p.at((210.0, f64::NAN)), (210, 150));
    }

    #[test]
    fn forged_activation_stamps_are_ignored() {
        let now = 5_000_000_000;
        assert_eq!(sane_stamp(4_000_000_000, now), 4_000_000_000);
        assert_eq!(sane_stamp(now + 500_000_000, now), now + 500_000_000);
        assert_eq!(sane_stamp(u64::MAX, now), 0);
        assert_eq!(sane_stamp(now + 2_000_000_000, now), 0);
    }

    #[test]
    fn owner_cycles_are_dropped() {
        use std::collections::HashMap;
        let m: HashMap<u64, u64> = [
            (1, 1),
            (2, 3),
            (3, 2),
            (4, 5),
            (6, 4),
            (7, 8),
            (8, 9),
            (9, 7),
            (10, 7),
        ]
        .into();
        let a = acyclic_owners(&m);
        // self-owned, the 2<->3 and 7->8->9->7 cycles and a chain into a cycle (10) go
        assert_eq!(a.get(&1), None);
        assert_eq!((a.get(&2), a.get(&3)), (None, None));
        assert_eq!((a.get(&7), a.get(&8), a.get(&9)), (None, None, None));
        assert_eq!(a.get(&4), Some(&5));
        assert_eq!(a.get(&6), Some(&4));
        assert_eq!(a.get(&10), None);
    }

    #[test]
    fn keys() {
        assert_eq!(special_vk(36), Some((0x0D, false)));
        assert_eq!(special_vk(123), Some((0x25, true)));
        assert_eq!(special_vk(0), None, "kVK_ANSI_A types text");
        assert_eq!(ansi_vk(35), Some(u16::from(b'P')));
        assert_eq!(ansi_vk(29), Some(0x30));
        assert_eq!(ansi_vk(42), Some(0xDC));
        assert_eq!(ansi_vk(36), None, "Return is a special key");
        assert_eq!(
            modifiers(true, false, true, false),
            [(VK_SHIFT, true), (VK_CONTROL, true), (VK_MENU, false)]
        );
    }

    /// Letters and what an accent makes of them.
    type Joined = &'static [(&'static str, &'static str)];

    /// Part of a macOS layout, as `UCKeyTranslate` answers for it (29 Dec 2026): the keys with
    /// (key code, Shift, Option, text, accent), and each accent alone and joined with letters.
    struct Fake {
        id: usize,
        keys: &'static [(u16, bool, bool, &'static str, u32)],
        accents: &'static [(u32, &'static str, Joined)],
    }

    impl Layout for Fake {
        fn id(&self) -> usize {
            self.id
        }
        fn press(&self, mac: u16, m: Mods, accent: u32) -> (String, u32) {
            assert!(
                !m.command || accent == 0,
                "a shortcut's letter joins nothing"
            );
            let of = |a: u32| self.accents.iter().find(|x| x.0 == a).expect("an accent");
            let (mut text, next) = self
                .keys
                .iter()
                .find(|k| k.0 == mac && k.1 == m.shift && k.2 == m.option)
                .map_or((String::new(), 0), |k| (k.3.to_string(), k.4));
            if m.caps && !m.option {
                text = text.to_uppercase();
            }
            if accent == 0 {
                return (text, next);
            }
            let (_, alone, joined) = of(accent);
            if next != 0 || text == " " {
                return (alone.to_string(), next);
            }
            match joined.iter().find(|j| j.0 == text) {
                Some(j) => (j.1.to_string(), 0),
                None => (format!("{alone}{text}"), 0),
            }
        }
    }

    const ACUTE: Joined = &[("a", "á"), ("A", "Á"), ("e", "é")];
    const GRAVE: Joined = &[("a", "à"), ("A", "À"), ("e", "è")];
    const CIRC: Joined = &[("a", "â"), ("A", "Â"), ("e", "ê")];
    const DIAER: Joined = &[("a", "ä"), ("u", "ü"), ("e", "ë")];
    const TILDE: Joined = &[("a", "ã"), ("n", "ñ")];

    static SPANISH: Fake = Fake {
        id: 1,
        keys: &[
            (0, false, false, "a", 0),
            (0, true, false, "A", 0),
            (7, false, false, "x", 0),
            (32, false, false, "u", 0),
            (45, false, false, "n", 0),
            (45, false, true, "\u{F8FF}", 0),
            (49, false, false, " ", 0),
            (49, false, true, "\u{A0}", 0),
            (3, false, true, "ƒ", 0),
            (14, false, true, "€", 0),
            (19, false, true, "@", 0),
            (20, false, true, "#", 0),
            (41, false, false, "ñ", 0),
            (33, false, false, "", 0x1_0001),
            (39, false, false, "", 0x2_0002),
            (33, true, false, "", 0x3_0003),
            (39, true, false, "", 0x4_0004),
            (41, false, true, "", 0x5_0005),
        ],
        accents: &[
            (0x1_0001, "`", GRAVE),
            (0x2_0002, "´", ACUTE),
            (0x3_0003, "^", CIRC),
            (0x4_0004, "¨", DIAER),
            (0x5_0005, "~", TILDE),
        ],
    };
    static FRENCH: Fake = Fake {
        id: 2,
        keys: &[
            (12, false, false, "a", 0),
            (14, false, false, "e", 0),
            (49, false, false, " ", 0),
            (23, false, true, "{", 0),
            (23, true, true, "[", 0),
            (30, false, true, "€", 0),
            (33, false, false, "", 0x1_0001),
            (42, false, false, "", 0x2_0002),
            (33, true, false, "", 0x3_0003),
            (45, false, true, "", 0x4_0004),
        ],
        accents: &[
            (0x1_0001, "^", CIRC),
            (0x2_0002, "`", GRAVE),
            (0x3_0003, "¨", DIAER),
            (0x4_0004, "~", TILDE),
        ],
    };
    static GERMAN: Fake = Fake {
        id: 3,
        keys: &[
            (0, false, false, "a", 0),
            (33, false, false, "ü", 0),
            (49, false, false, " ", 0),
            (37, false, true, "@", 0),
            (14, false, true, "€", 0),
            (26, true, true, "\\", 0),
            (24, false, false, "", 0x2_0002),
            (10, false, false, "", 0x1_0001),
            (45, false, true, "", 0x5_0005),
            (32, false, true, "", 0x4_0004),
        ],
        accents: &[
            (0x1_0001, "^", CIRC),
            (0x2_0002, "´", ACUTE),
            (0x4_0004, "¨", DIAER),
            (0x5_0005, "~", TILDE),
        ],
    };
    static PORTUGUESE: Fake = Fake {
        id: 4,
        keys: &[
            (0, false, false, "a", 0),
            (49, false, false, " ", 0),
            (30, false, false, "", 0x1_0001),
            (39, false, false, "", 0x2_0002),
            (39, false, true, "", 0x6_0006),
        ],
        accents: &[
            (0x1_0001, "´", ACUTE),
            (0x2_0002, "~", TILDE),
            (0x6_0006, "˜", TILDE),
        ],
    };
    static US: Fake = Fake {
        id: 5,
        keys: &[
            (0, false, false, "a", 0),
            (49, false, false, " ", 0),
            (50, false, false, "`", 0),
            (50, true, false, "~", 0),
            (3, false, true, "ƒ", 0),
            (14, false, true, "", 0x1_0001),
            (45, false, true, "", 0x5_0005),
            (50, false, true, "", 0x2_0002),
        ],
        accents: &[
            (0x1_0001, "´", ACUTE),
            (0x2_0002, "`", GRAVE),
            (0x5_0005, "˜", TILDE),
        ],
    };
    static US_INTERNATIONAL: Fake = Fake {
        id: 6,
        keys: &[
            (0, false, false, "a", 0),
            (49, false, false, " ", 0),
            (39, false, false, "", 0x1_0001),
            (50, true, false, "", 0x6_0006),
            (45, false, true, "", 0x6_0006),
        ],
        accents: &[(0x1_0001, "'", ACUTE), (0x6_0006, "~", TILDE)],
    };

    const NONE: Mods = Mods {
        shift: false,
        control: false,
        command: false,
        option: false,
        caps: false,
    };
    const SHIFT: Mods = Mods {
        shift: true,
        ..NONE
    };
    const OPTION: Mods = Mods {
        option: true,
        ..NONE
    };

    /// A person at a keyboard: what goes to Windows, one word per record ("+12" and "-12" a key
    /// down and up, in hex; a letter as itself).
    struct Person(Keyboard, &'static dyn Layout);

    impl Person {
        fn at(layout: &'static dyn Layout) -> Person {
            Person(Keyboard::new(true, true, true, false), layout)
        }
        fn words(out: Vec<Input>) -> String {
            let word = |i: Input| match i {
                Input::Key { vk, down, .. } => format!("{}{vk:x}", if down { '+' } else { '-' }),
                Input::Char { unit } => char::from_u32(unit.into()).unwrap().to_string(),
                other => panic!("{other:?}"),
            };
            out.into_iter().map(word).collect::<Vec<_>>().join(" ")
        }
        fn event(&mut self, mac: u16, down: bool, repeat: bool, mods: Mods) -> String {
            // as NSEvent's `characters`: an accent key types nothing and joins nothing
            let (text, _) = self.1.press(mac, mods, 0);
            let e = KeyEvent {
                mac,
                down,
                repeat,
                mods,
                text: &text,
            };
            let mut out = vec![];
            self.0.key(&e, self.1, &mut out);
            Self::words(out)
        }
        fn down(&mut self, mac: u16, mods: Mods) -> String {
            self.event(mac, true, false, mods)
        }
        fn up(&mut self, mac: u16, mods: Mods) -> String {
            self.event(mac, false, false, mods)
        }
        fn tap(&mut self, mac: u16, mods: Mods) -> String {
            let mut s = self.down(mac, mods);
            let up = self.up(mac, mods);
            if !s.is_empty() && !up.is_empty() {
                s.push(' ');
            }
            s + &up
        }
        fn mods(&mut self, mods: Mods) -> String {
            let mut out = vec![];
            self.0.modifiers(mods, &mut out);
            Self::words(out)
        }
        fn leave(&mut self) -> String {
            let mut out = vec![];
            self.0.leave(&mut out);
            Self::words(out)
        }
    }

    #[test]
    fn a_sign_made_with_option_is_typed_with_alt_up_and_no_menu() {
        let mut p = Person::at(&SPANISH);
        assert_eq!(p.mods(OPTION), "+12");
        assert_eq!(p.down(19, OPTION), "+e8 -e8 -12 @");
        assert_eq!(p.event(19, true, true, OPTION), "@", "held down");
        assert_eq!(p.up(19, OPTION), "");
        assert_eq!(p.tap(20, OPTION), "#", "a second one");
        assert_eq!(p.mods(NONE), "", "Option up: Alt is up already");
        assert_eq!(p.mods(OPTION), "+12", "the next Option is Alt again");
        assert_eq!(p.mods(NONE), "-12");
        // Option released first
        p.mods(OPTION);
        assert_eq!(p.down(19, OPTION), "+e8 -e8 -12 @");
        assert_eq!(p.mods(NONE), "");
        assert_eq!(p.up(19, NONE), "");
        assert_eq!(p.tap(0, NONE), "a");
        // the window loses the keyboard in the middle
        p.mods(OPTION);
        p.down(19, OPTION);
        assert_eq!(p.leave(), "");
        assert_eq!(p.tap(0, NONE), "a");
    }

    #[test]
    fn every_sign_on_the_list_is_typed() {
        for (mac, t) in SIGNS.iter().enumerate() {
            let mut k = Keyboard::new(true, false, false, false);
            let text = t.to_string();
            let e = |mods| KeyEvent {
                mac: mac as u16,
                down: true,
                repeat: false,
                mods,
                text: &text,
            };
            for other in [
                NONE,
                Mods {
                    control: true,
                    ..OPTION
                },
                Mods {
                    command: true,
                    ..OPTION
                },
            ] {
                assert_eq!(k.made(&e(other), &US, &mut vec![]), None, "{t} {other:?}");
            }
            assert_eq!(
                k.made(&e(OPTION), &US, &mut vec![]).as_deref(),
                Some(text.as_str())
            );
        }
    }

    #[test]
    fn signs_and_the_euro_on_other_keyboards() {
        let mut p = Person::at(&GERMAN);
        p.mods(OPTION);
        assert_eq!(p.tap(37, OPTION), "+e8 -e8 -12 @");
        assert_eq!(p.tap(14, OPTION), "€");
        p.mods(NONE);
        let both = Mods {
            shift: true,
            ..OPTION
        };
        assert_eq!(p.mods(OPTION), "+12");
        assert_eq!(p.mods(both), "+10");
        assert_eq!(p.tap(26, both), "+e8 -e8 -12 \\");
        assert_eq!(p.mods(NONE), "-10");
        let mut p = Person::at(&FRENCH);
        p.mods(OPTION);
        assert_eq!(p.tap(23, OPTION), "+e8 -e8 -12 {");
        assert_eq!(p.tap(30, OPTION), "€");
        let mut p = Person::at(&SPANISH);
        p.mods(OPTION);
        assert_eq!(p.tap(14, OPTION), "+e8 -e8 -12 €");
        assert_eq!(p.mods(NONE), "", "no menu for the next letter");
    }

    #[test]
    fn polish_letters_made_with_option_are_typed() {
        let both = Mods {
            shift: true,
            ..OPTION
        };
        let press = |mac: u16, mods, text: &str| {
            let e = KeyEvent {
                mac,
                down: true,
                repeat: false,
                mods,
                text,
            };
            let mut p = Person::at(&US);
            p.mods(mods);
            let mut out = vec![];
            p.0.key(&e, &US, &mut out);
            Person::words(out)
        };
        for (mac, small, capital) in [
            (0, "ą", "Ą"),
            (8, "ć", "Ć"),
            (14, "ę", "Ę"),
            (37, "ł", "Ł"),
            (45, "ń", "Ń"),
            (31, "ó", "Ó"),
            (1, "ś", "Ś"),
            (7, "ź", "Ź"),
            (6, "ż", "Ż"),
        ] {
            assert_eq!(press(mac, OPTION, small), format!("+e8 -e8 -12 {small}"));
            assert_eq!(press(mac, both, capital), format!("+e8 -e8 -12 {capital}"));
        }
        assert_eq!(press(3, OPTION, "ń"), "+46", "Alt+F on a Polish keyboard");
        assert_eq!(press(4, both, "Ó"), "+48", "Alt+Shift+H on a US one");
        assert_eq!(press(31, OPTION, "ø"), "+4f", "Alt+O on a US one");
        let control = Mods {
            control: true,
            ..OPTION
        };
        assert_eq!(press(0, control, "ą"), "+41");
    }

    /// A person whose plain characters go as keys.
    fn real(layout: &'static dyn Layout) -> Person {
        Person(Keyboard::new(true, true, true, true), layout)
    }

    #[test]
    fn a_held_letter_is_a_held_key() {
        for layout in [&L_US, &L_SPANISH, &L_GERMAN] {
            let mut p = real(layout);
            for (mac, vk) in [(13, "57"), (0, "41"), (1, "53"), (2, "44")] {
                assert_eq!(p.down(mac, NONE), format!("+{vk}"));
                assert_eq!(p.event(mac, true, true, NONE), format!("+{vk}"));
                assert_eq!(p.up(mac, NONE), format!("-{vk}"));
            }
            // two at once, and Shift pressed and released while they are held
            assert_eq!(p.down(13, NONE), "+57");
            assert_eq!(p.down(2, NONE), "+44");
            assert_eq!(p.mods(SHIFT), "+10");
            assert_eq!(p.up(13, SHIFT), "-57");
            assert_eq!(p.mods(NONE), "-10");
            assert_eq!(p.up(2, NONE), "-44");
        }
        assert_eq!(
            real(&L_FRENCH).tap(13, NONE),
            "+5a -5a",
            "the Z of a French keyboard"
        );
        assert_eq!(real(&US).tap(49, NONE), "+20 -20", "Space");
    }

    #[test]
    fn a_held_key_goes_up_whatever_comes_between() {
        let mut p = real(&L_US);
        // Option, Control or Command pressed after it
        for mods in [OPTION, CONTROL] {
            p.down(13, NONE);
            p.mods(mods);
            assert_eq!(p.up(13, mods), "-57");
            p.mods(NONE);
        }
        p.down(13, NONE);
        p.mods(COMMAND);
        assert_eq!(p.mods(NONE), "-57 -11");
        // Option released before the key
        p.mods(OPTION);
        assert_eq!(p.down(3, OPTION), "+46");
        assert_eq!(p.mods(NONE), "-12");
        assert_eq!(p.up(3, NONE), "-46");
        // the window loses the keyboard
        p.down(13, NONE);
        p.down(0, NONE);
        assert_eq!(p.leave(), "-57 -41");
        assert_eq!(p.up(13, NONE), "");
        // a key that began as a key stays one: Control+Option+2, Control released, 2 repeats
        let mut p = real(&SPANISH);
        let both = Mods {
            control: true,
            ..OPTION
        };
        p.mods(both);
        assert_eq!(p.down(19, both), "+32");
        p.mods(OPTION);
        assert_eq!(p.event(19, true, true, OPTION), "+32");
        assert_eq!(p.up(19, OPTION), "-32");
    }

    #[test]
    fn typed_text_is_the_same_with_real_keys() {
        let mut p = real(&SPANISH);
        assert_eq!(p.tap(0, NONE), "+41 -41");
        p.mods(SHIFT);
        assert_eq!(p.tap(0, SHIFT), "+41 -41");
        p.mods(NONE);
        assert_eq!(p.tap(41, NONE), "ñ");
        let caps = Mods { caps: true, ..NONE };
        assert_eq!(p.tap(0, caps), "A", "Caps Lock is the Mac's own");
        assert_eq!(p.tap(39, NONE), "");
        assert_eq!(p.tap(0, NONE), "á");
        assert_eq!(p.tap(0, NONE), "+41 -41");
        assert_eq!(p.tap(39, NONE), "");
        assert_eq!(p.tap(49, NONE), "´");
        assert_eq!(p.mods(OPTION), "+12");
        assert_eq!(p.tap(19, OPTION), "+e8 -e8 -12 @");
        assert_eq!(p.mods(NONE), "");
        assert_eq!(p.tap(0, NONE), "+41 -41");
        // an accented letter held down goes on as the plain one
        p.tap(39, NONE);
        assert_eq!(p.down(0, NONE), "á");
        assert_eq!(p.event(0, true, true, NONE), "+41");
        assert_eq!(p.up(0, NONE), "-41");
    }

    #[test]
    fn only_letters_digits_and_space_have_a_key() {
        for (mac, text, shift, want) in [
            (19, "2", false, Some(0x32)),
            (19, "2", true, None), // a French digit: Windows would make @
            (19, "@", true, None),
            (0, "a", false, Some(0x41)),
            (0, "A", true, Some(0x41)),
            (0, "A", false, None), // Caps Lock
            (0, "a", true, None),
            (49, " ", false, Some(0x20)),
            (49, " ", true, Some(0x20)),
            (83, "1", false, None), // the number pad
        ] {
            assert_eq!(typed_vk(mac, text, shift), want, "{mac} {text:?} {shift}");
        }
        for t in ["", "ñ", "é", "€", "ab", "-", "/", "\r", "\u{1F600}"] {
            for shift in [false, true] {
                assert_eq!(typed_vk(0, t, shift), None, "{t:?}");
            }
        }
    }

    #[test]
    fn a_held_key_whose_character_changes_goes_up_first() {
        static KEYS: Fake = Fake {
            id: 9,
            keys: &[
                (0, false, false, "a", 0),
                (0, true, false, "A", 0),
                (19, false, false, "2", 0),
                (19, false, true, "@", 0),
                (26, false, false, "7", 0),
                (26, true, false, "/", 0),
            ],
            accents: &[],
        };
        let mut p = real(&KEYS);
        assert_eq!(p.down(26, NONE), "+37");
        assert_eq!(p.event(26, true, true, SHIFT), "+10 -37 /");
        assert_eq!(p.up(26, SHIFT), "");
        assert_eq!(p.mods(NONE), "-10");
        // back to the digit, and the key is held again
        p.mods(SHIFT);
        assert_eq!(p.down(26, SHIFT), "/");
        assert_eq!(p.event(26, true, true, NONE), "-10 +37");
        assert_eq!(p.up(26, NONE), "-37");
        // a letter stays the same key with Shift
        assert_eq!(p.down(0, NONE), "+41");
        assert_eq!(p.event(0, true, true, SHIFT), "+10 +41");
        assert_eq!(p.up(0, SHIFT), "-41");
        p.mods(NONE);
        // Option on a held 2 makes no @, and the key still goes up
        assert_eq!(p.down(19, NONE), "+32");
        assert_eq!(p.event(19, true, true, OPTION), "+12 +32");
        assert_eq!(p.up(19, OPTION), "-32");
    }

    #[test]
    fn leaving_the_window_with_option_down_opens_no_menu() {
        for layout in [&SPANISH, &US] {
            let mut p = Person::at(layout);
            assert_eq!(p.mods(OPTION), "+12");
            assert_eq!(p.leave(), "+e8 -e8 -12");
            assert_eq!(p.leave(), "");
            assert_eq!(p.tap(0, NONE), "a", "back again");
            p.mods(OPTION);
            assert_eq!(p.mods(NONE), "-12", "Alt alone is still the menu");
        }
        let mut p = Person::at(&SPANISH);
        p.mods(SHIFT);
        assert_eq!(p.leave(), "-10");
        p.0.signs = false;
        p.mods(OPTION);
        assert_eq!(p.leave(), "-12", "as before with the switch off");
    }

    #[test]
    fn alt_and_a_key_stays_alt_and_the_key() {
        for layout in [&SPANISH, &US] {
            let mut p = Person::at(layout);
            assert_eq!(p.mods(OPTION), "+12");
            assert_eq!(p.mods(NONE), "-12", "Alt alone");
            p.mods(OPTION);
            assert_eq!(p.tap(3, OPTION), "+46 -46", "Alt+F");
            assert_eq!(p.tap(118, OPTION), "+73 -73", "Alt+F4");
            assert_eq!(p.tap(123, OPTION), "+25 -25", "Alt+Left");
            assert_eq!(p.mods(NONE), "-12");
        }
        // after a sign with Option still down
        let mut p = Person::at(&SPANISH);
        p.mods(OPTION);
        p.tap(19, OPTION);
        assert_eq!(p.tap(3, OPTION), "+12 +46 -46");
        assert_eq!(p.mods(NONE), "-12");
        // the accents a US keyboard makes with Option are menu keys
        let mut p = Person::at(&US);
        p.mods(OPTION);
        assert_eq!(p.tap(14, OPTION), "+45 -45", "Alt+E");
        assert_eq!(p.tap(45, OPTION), "+4e -4e", "Alt+N");
        assert_eq!(p.tap(50, OPTION), "+c0 -c0");
        assert_eq!(p.mods(NONE), "-12");
        assert_eq!(p.tap(0, NONE), "a", "no accent waits");
        // and so where ~ has a key of its own, or the accent is no ~
        let mut p = Person::at(&US_INTERNATIONAL);
        p.mods(OPTION);
        assert_eq!(p.tap(45, OPTION), "+4e -4e");
        let mut p = Person::at(&PORTUGUESE);
        p.mods(OPTION);
        assert_eq!(p.tap(39, OPTION), "+de -de");
        let mut p = Person::at(&GERMAN);
        p.mods(OPTION);
        assert_eq!(p.tap(32, OPTION), "+55 -55", "Alt+U");
    }

    #[test]
    fn an_accent_joins_the_next_letter() {
        for (layout, accent, mods, mac, want) in [
            (&SPANISH, 39, NONE, 0, "á"),
            (&SPANISH, 33, NONE, 0, "à"),
            (&SPANISH, 39, SHIFT, 32, "ü"),
            (&SPANISH, 39, NONE, 49, "´"),
            (&SPANISH, 39, NONE, 7, "´ x"),
            (&FRENCH, 33, NONE, 14, "ê"),
            (&FRENCH, 33, SHIFT, 14, "ë"),
            (&FRENCH, 42, NONE, 12, "à"),
            (&GERMAN, 24, NONE, 0, "á"),
            (&GERMAN, 10, NONE, 49, "^"),
            (&PORTUGUESE, 39, NONE, 0, "ã"),
            (&PORTUGUESE, 39, NONE, 49, "~"),
            (&US_INTERNATIONAL, 39, NONE, 0, "á"),
            (&US_INTERNATIONAL, 39, NONE, 49, "'"),
        ] {
            let mut p = Person::at(layout);
            p.mods(mods);
            assert_eq!(p.down(accent, mods), "", "{want}: the accent alone");
            assert_eq!(p.event(accent, true, true, mods), "", "{want}: held down");
            assert_eq!(p.up(accent, mods), "");
            p.mods(NONE);
            assert_eq!(p.tap(mac, NONE), want);
            assert_eq!(p.tap(49, NONE), " ", "{want}: nothing waits any more");
        }
    }

    #[test]
    fn an_accent_keeps_waiting_while_shift_changes() {
        let mut p = Person::at(&SPANISH);
        p.tap(39, NONE);
        assert_eq!(p.mods(SHIFT), "+10");
        assert_eq!(p.tap(0, SHIFT), "Á");
        p.mods(NONE);
        p.tap(39, NONE);
        let caps = Mods { caps: true, ..NONE };
        assert_eq!(p.tap(0, caps), "Á");
        // twice the accent, then a letter
        p.tap(39, NONE);
        assert_eq!(p.tap(39, NONE), "´");
        assert_eq!(p.tap(0, NONE), "á");
        // a held letter repeats without the accent
        p.tap(39, NONE);
        assert_eq!(p.down(0, NONE), "á");
        assert_eq!(p.event(0, true, true, NONE), "a");
        // a sign after it
        p.tap(39, NONE);
        p.mods(OPTION);
        assert_eq!(p.tap(19, OPTION), "+e8 -e8 -12 ´ @");
    }

    #[test]
    fn the_tilde_made_with_option_waits_with_alt_up() {
        for (layout, mac) in [(&SPANISH, 41), (&FRENCH, 45), (&GERMAN, 45)] {
            let mut p = Person::at(layout);
            assert_eq!(p.mods(OPTION), "+12");
            assert_eq!(p.tap(mac, OPTION), "+e8 -e8 -12");
            assert_eq!(p.mods(NONE), "", "no menu");
            assert_eq!(p.tap(49, NONE), "~");
        }
        let mut p = Person::at(&SPANISH);
        p.mods(OPTION);
        p.tap(41, OPTION);
        p.mods(NONE);
        assert_eq!(p.tap(45, NONE), "ñ");
    }

    #[test]
    fn other_keys_end_a_waiting_accent() {
        let command = Mods {
            command: true,
            ..NONE
        };
        let mut p = Person::at(&SPANISH);
        p.tap(39, NONE);
        p.mods(command);
        assert_eq!(p.tap(7, command), "+58 -58", "Command+X");
        p.mods(NONE);
        assert_eq!(p.tap(0, NONE), "a");
        p.tap(39, NONE);
        p.mods(OPTION);
        assert_eq!(p.tap(3, OPTION), "+46 -46", "Alt+F");
        p.mods(NONE);
        assert_eq!(p.tap(0, NONE), "a");
        p.tap(39, NONE);
        assert_eq!(p.tap(51, NONE), "", "Backspace takes only the accent");
        assert_eq!(p.tap(51, NONE), "+8 -8");
        p.tap(39, NONE);
        assert_eq!(p.tap(53, NONE), "+1b -1b", "Escape");
        assert_eq!(p.tap(0, NONE), "a");
        p.tap(33, NONE);
        assert_eq!(p.tap(36, NONE), "` +d -d", "Return");
        p.tap(39, NONE);
        assert_eq!(p.leave(), "");
        assert_eq!(p.tap(0, NONE), "a");
        p.tap(39, NONE);
        p.0.forget_accent();
        assert_eq!(p.tap(0, NONE), "a");
        p.tap(39, NONE);
        p.1 = &GERMAN;
        assert_eq!(p.tap(0, NONE), "a", "another layout");
    }

    #[test]
    fn the_switches_bring_the_old_keys_back() {
        let mut p = Person::at(&SPANISH);
        p.0.signs = false;
        p.mods(OPTION);
        assert_eq!(p.tap(19, OPTION), "+32 -32");
        assert_eq!(p.tap(41, OPTION), "+ba -ba");
        assert_eq!(p.mods(NONE), "-12");
        p.tap(39, NONE);
        assert_eq!(p.tap(0, NONE), "á");
        let mut p = Person::at(&SPANISH);
        p.0.accents = false;
        p.tap(39, NONE);
        assert_eq!(p.tap(0, NONE), "a");
        p.mods(OPTION);
        assert_eq!(p.tap(41, OPTION), "+ba -ba");
        assert_eq!(p.tap(19, OPTION), "+e8 -e8 -12 @");
    }

    /// The letter keys of a macOS layout by US position (A to Z, then ; and ,): what they type
    /// alone and with Command.
    struct Letters(&'static str, &'static str);

    impl Letters {
        const KEYS: [u16; 28] = [
            0, 11, 8, 2, 14, 3, 5, 4, 34, 38, 40, 37, 46, 45, 31, 35, 12, 15, 1, 17, 32, 9, 13, 7,
            16, 6, 41, 43,
        ];
    }

    impl Layout for Letters {
        fn id(&self) -> usize {
            7
        }
        fn press(&self, mac: u16, m: Mods, _accent: u32) -> (String, u32) {
            let row = if m.command { self.1 } else { self.0 };
            let c = Self::KEYS
                .iter()
                .position(|k| *k == mac)
                .and_then(|i| row.chars().nth(i));
            (c.map(String::from).unwrap_or_default(), 0)
        }
    }

    static L_US: Letters = Letters(
        "abcdefghijklmnopqrstuvwxyz;,",
        "abcdefghijklmnopqrstuvwxyz;,",
    );
    static L_SPANISH: Letters = Letters(
        "abcdefghijklmnopqrstuvwxyzñ,",
        "abcdefghijklmnopqrstuvwxyzñ,",
    );
    static L_RUSSIAN: Letters = Letters(
        "фисвуапршолдьтщзйкыегмцчняжб",
        "abcdefghijklmnopqrstuvwxyz;,",
    );
    static L_RUSSIAN_PHONETIC: Letters = Letters(
        "абцдефгчийклмнопярстувшхыз;,",
        "abcdefghijklmnopqrstuvwxyz;,",
    );
    static L_CYRILLIC_ONLY: Letters = Letters(
        "фисвуапршолдьтщзйкыегмцчняжб",
        "фисвуапршолдьтщзйкыегмцчняжб",
    );
    static L_FRENCH: Letters = Letters(
        "qbcdefghijkl,noparstuvzxywm;",
        "qbcdefghijkl,noparstuvzxywm;",
    );
    static L_GERMAN: Letters = Letters(
        "abcdefghijklmnopqrstuvwxzyö,",
        "abcdefghijklmnopqrstuvwxzyö,",
    );

    const COMMAND: Mods = Mods {
        command: true,
        ..NONE
    };
    const CONTROL: Mods = Mods {
        control: true,
        ..NONE
    };

    fn shortcut(layout: &'static dyn Layout, mac: u16, mods: Mods) -> String {
        let mut p = Person::at(layout);
        p.mods(mods);
        p.down(mac, mods)
    }

    #[test]
    fn a_shortcuts_letter_is_the_one_on_the_key() {
        for mods in [COMMAND, CONTROL] {
            for (layout, mac, vk) in [
                (&L_FRENCH, 12, b'A'),
                (&L_FRENCH, 0, b'Q'),
                (&L_FRENCH, 13, b'Z'),
                (&L_FRENCH, 6, b'W'),
                (&L_FRENCH, 41, b'M'),
                (&L_FRENCH, 8, b'C'),
                (&L_GERMAN, 16, b'Z'),
                (&L_GERMAN, 6, b'Y'),
                (&L_GERMAN, 0, b'A'),
            ] {
                assert_eq!(shortcut(layout, mac, mods), format!("+{vk:x}"));
            }
        }
    }

    #[test]
    fn other_layouts_keep_their_shortcuts() {
        for layout in [
            &L_US,
            &L_SPANISH,
            &L_RUSSIAN,
            &L_RUSSIAN_PHONETIC,
            &L_CYRILLIC_ONLY,
        ] {
            for mac in 0..=50 {
                let want = ansi_vk(mac).map_or(String::new(), |vk| format!("+{vk:x}"));
                if special_vk(mac).is_none() {
                    assert_eq!(shortcut(layout, mac, COMMAND), want, "{mac}");
                }
            }
        }
        assert_eq!(
            shortcut(&L_FRENCH, 18, COMMAND),
            "+31",
            "a digit by its position"
        );
        assert_eq!(shortcut(&L_GERMAN, 41, COMMAND), "+ba", "ö by its position");
    }

    #[test]
    fn letters_without_a_shortcut_are_as_before() {
        let mut p = Person::at(&L_FRENCH);
        assert_eq!(p.tap(13, NONE), "z");
        p.mods(OPTION);
        assert_eq!(p.tap(12, OPTION), "+51 -51", "Alt by position");
    }

    #[test]
    fn a_shortcuts_key_goes_up_as_it_went_down() {
        let mut p = Person::at(&L_FRENCH);
        assert_eq!(p.mods(CONTROL), "+11");
        assert_eq!(p.tap(12, CONTROL), "+41 -41");
        assert_eq!(p.down(12, CONTROL), "+41");
        assert_eq!(p.event(12, true, true, CONTROL), "+41", "held down");
        assert_eq!(p.mods(NONE), "-11");
        assert_eq!(p.up(12, NONE), "-41", "Control up first");
        assert_eq!(p.up(12, NONE), "");
        // no key-up comes while Command is down
        assert_eq!(p.mods(COMMAND), "+11");
        assert_eq!(p.down(12, COMMAND), "+41");
        assert_eq!(p.down(8, COMMAND), "+43");
        assert_eq!(p.mods(NONE), "-41 -43 -11");
        // the layout changes, the window loses the keyboard
        p.mods(CONTROL);
        p.down(12, CONTROL);
        p.1 = &L_US;
        assert_eq!(p.down(12, CONTROL), "-41 +51");
        assert_eq!(p.leave(), "-51 -11");
        assert_eq!(p.up(12, NONE), "");
    }

    #[test]
    fn shortcuts_by_position_with_the_switch_off() {
        let mut p = Person::at(&L_FRENCH);
        p.0.letters = false;
        p.mods(COMMAND);
        assert_eq!(p.down(12, COMMAND), "+51");
        assert_eq!(p.mods(NONE), "-11");
        p.mods(CONTROL);
        assert_eq!(p.tap(12, CONTROL), "+51 -51");
    }

    #[test]
    fn key_codes_beyond_the_list_are_harmless() {
        let mut k = Keyboard::new(true, true, true, false);
        for mac in [127, 128, u16::MAX] {
            for down in [true, false] {
                let e = KeyEvent {
                    mac,
                    down,
                    repeat: false,
                    mods: OPTION,
                    text: "@",
                };
                k.key(&e, &US, &mut vec![]);
            }
        }
    }
}
