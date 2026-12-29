//! Pure mapping rules between the Mac and the environment: where a frame's window goes on
//! the Mac screen, which Windows pixel a point in a presented window is, and which Windows
//! virtual key a Mac key is. No AppKit here (tested on any host).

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
}
