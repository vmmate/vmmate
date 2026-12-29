//! Key names and chords for `key` (e.g. "enter", "f5", "ctrl+s", "alt+f4",
//! "ctrl+shift+t"), and the window messages a chord becomes. Shared by the helper and the
//! controller (included via `#[path]`), so the controller validates exactly what the
//! helper accepts.

#![allow(
    dead_code,
    reason = "shared by the helper and the controller via #[path]; each uses a different subset"
)]

pub const VK_SHIFT: u32 = 0x10;
pub const VK_CONTROL: u32 = 0x11;
pub const VK_MENU: u32 = 0x12;
pub const VK_LSHIFT: u32 = 0xA0;
pub const VK_LCONTROL: u32 = 0xA2;
pub const VK_LMENU: u32 = 0xA4;

pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_SYSKEYUP: u32 = 0x0105;

/// Named keys, as listed in errors and the tool description.
pub const NAMES: &str = "enter, tab, escape, backspace, delete, insert, space, left, up, right, down, home, end, pageup, pagedown, f1-f12, a-z, 0-9, alt (alone: a tap, e.g. Office KeyTips)";

/// Virtual-key code of one key name (case-insensitive), or None.
pub fn vk(name: &str) -> Option<u32> {
    let n = name.to_ascii_lowercase();
    Some(match n.as_str() {
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "escape" | "esc" => 0x1B,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "space" => 0x20,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        // Alt pressed and released alone (a tap): what shows Office's ribbon KeyTips and
        // activates a menu bar. Only as the whole key, never after a modifier (`parse`).
        "alt" | "menu" => VK_MENU,
        _ => {
            let b = n.as_bytes();
            if b.len() == 1 && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) {
                // 'A'..'Z' and '0'..'9' are their own virtual-key codes.
                return Some(u32::from(b[0].to_ascii_uppercase()));
            }
            if let Some(num) = n.strip_prefix('f').and_then(|d| d.parse::<u32>().ok())
                && (1..=12).contains(&num)
            {
                return Some(0x6F + num);
            }
            return None;
        }
    })
}

/// Keys whose scan code carries the "extended" flag (bit 24 of lParam): the navigation
/// block and arrows, as a real keyboard reports them.
pub fn extended(vk: u32) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2D | 0x2E)
}

/// A key with the modifiers held while it is pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub vk: u32,
}

impl Chord {
    pub fn has_modifiers(&self) -> bool {
        self.ctrl || self.alt || self.shift
    }

    /// Alt alone, pressed and released ("alt").
    pub fn is_alt_tap(&self) -> bool {
        self.vk == VK_MENU && !self.has_modifiers()
    }

    /// Alt without Ctrl makes every key message a WM_SYS* one (with the Alt context bit),
    /// which is what menus' mnemonics and Alt+F4 react to.
    pub fn sys(&self) -> bool {
        self.alt && !self.ctrl
    }

    /// The keyboard-state entries that read as held (0x80) while the chord is processed:
    /// GetKeyState/GetKeyboardState in the app, TranslateAccelerator, TranslateMessage.
    pub fn held(&self) -> Vec<u32> {
        let mut v = Vec::new();
        if self.ctrl {
            v.extend([VK_CONTROL, VK_LCONTROL]);
        }
        if self.alt {
            v.extend([VK_MENU, VK_LMENU]);
        }
        if self.shift {
            v.extend([VK_SHIFT, VK_LSHIFT]);
        }
        v
    }

    /// The messages a keyboard sends for the chord, in order: modifiers down (Ctrl, Alt,
    /// Shift), the key down and up, modifiers up in reverse. `scan` maps a virtual key to
    /// its scan code. Each item: (message, wParam = virtual key, lParam).
    pub fn messages(&self, scan: impl Fn(u32) -> u32) -> Vec<(u32, usize, isize)> {
        if self.is_alt_tap() {
            // a lone Alt: WM_SYSKEYDOWN with the context bit (Alt is down), WM_SYSKEYUP
            // without it (Alt itself released), as a keyboard sends them
            let l = scan(VK_MENU);
            return vec![
                (
                    WM_SYSKEYDOWN,
                    VK_MENU as usize,
                    lparam(l, false, true, false),
                ),
                (WM_SYSKEYUP, VK_MENU as usize, lparam(l, false, false, true)),
            ];
        }
        let sys = self.sys();
        let (down, up) = if sys {
            (WM_SYSKEYDOWN, WM_SYSKEYUP)
        } else {
            (WM_KEYDOWN, WM_KEYUP)
        };
        let mods: Vec<u32> = [
            (self.ctrl, VK_CONTROL),
            (self.alt, VK_MENU),
            (self.shift, VK_SHIFT),
        ]
        .into_iter()
        .filter_map(|(on, vk)| on.then_some(vk))
        .collect();
        let mut out = Vec::new();
        let mut alt_down = false;
        for &m in &mods {
            alt_down |= m == VK_MENU;
            out.push((
                down,
                m as usize,
                lparam(scan(m), false, sys && alt_down, false),
            ));
        }
        let ext = extended(self.vk);
        out.push((
            down,
            self.vk as usize,
            lparam(scan(self.vk), ext, sys, false),
        ));
        out.push((up, self.vk as usize, lparam(scan(self.vk), ext, sys, true)));
        for &m in mods.iter().rev() {
            if m == VK_MENU {
                alt_down = false;
            }
            out.push((
                up,
                m as usize,
                lparam(scan(m), false, sys && alt_down, true),
            ));
        }
        out
    }
}

/// Key strokes: (virtual key, down).
pub type Strokes = Vec<(u32, bool)>;

impl Chord {
    /// The key strokes a keyboard makes for the chord, for hardware input (SendInput):
    /// modifiers down (Ctrl, Alt, Shift), the key down; then (`release`) the key up and the
    /// modifiers up in reverse. Each item: (virtual key, down).
    pub fn strokes(&self) -> (Strokes, Strokes) {
        let mods: Vec<u32> = [
            (self.ctrl, VK_CONTROL),
            (self.alt, VK_MENU),
            (self.shift, VK_SHIFT),
        ]
        .into_iter()
        .filter_map(|(on, vk)| on.then_some(vk))
        .collect();
        let mut press: Vec<(u32, bool)> = mods.iter().map(|&m| (m, true)).collect();
        press.push((self.vk, true));
        let mut release = vec![(self.vk, false)];
        release.extend(mods.iter().rev().map(|&m| (m, false)));
        (press, release)
    }
}

/// lParam of a key message: repeat count 1, scan code, extended flag, Alt context code
/// (bit 29, WM_SYS* only), and for a release the previous-state and transition bits.
pub fn lparam(scan: u32, extended: bool, alt: bool, up: bool) -> isize {
    let mut l: u32 = 1 | (scan & 0xFF) << 16;
    if extended {
        l |= 1 << 24;
    }
    if alt {
        l |= 1 << 29;
    }
    if up {
        l |= (1 << 30) | (1 << 31);
    }
    l as i32 as isize
}

/// Parse "enter", "F5", "ctrl+s", "Ctrl+Shift+T", "alt+f4": modifiers (ctrl/control,
/// alt, shift) joined with '+' before exactly one key.
pub fn parse(spec: &str) -> Result<Chord, String> {
    let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
    let (key, mods) = parts.split_last().ok_or("empty key")?;
    let mut c = Chord {
        ctrl: false,
        alt: false,
        shift: false,
        vk: 0,
    };
    for m in mods {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => c.ctrl = true,
            "alt" => c.alt = true,
            "shift" => c.shift = true,
            "" => return Err(format!("{spec:?}: empty part (write \"ctrl+s\")")),
            other => {
                return Err(format!(
                    "{spec:?}: {other:?} is not a modifier (ctrl, alt, shift); the key comes last"
                ));
            }
        }
    }
    c.vk = vk(key).ok_or_else(|| format!("unknown key {key:?} in {spec:?}; keys: {NAMES}"))?;
    if c.vk == VK_MENU && c.has_modifiers() {
        return Err(format!(
            "{spec:?}: alt is a key only alone (a tap); with other keys it is a modifier (\"alt+h\")"
        ));
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_chords_parse() {
        assert_eq!(vk("Enter"), Some(0x0D));
        assert_eq!(vk("f1"), Some(0x70));
        assert_eq!(vk("F12"), Some(0x7B));
        assert_eq!(vk("s"), Some(0x53));
        assert_eq!(vk("7"), Some(0x37));
        for bad in ["f13", "f0", "nope", "", "ab", "é"] {
            assert_eq!(vk(bad), None, "{bad}");
        }
        let c = parse("Ctrl+Shift+T").unwrap();
        assert!(c.ctrl && c.shift && !c.alt && c.vk == 0x54);
        assert!(!parse("enter").unwrap().has_modifiers());
        assert!(parse("alt+f4").unwrap().sys());
        assert!(!parse("ctrl+alt+del").unwrap().sys());
        assert!(parse("ctrl+").unwrap_err().contains("unknown key"));
        assert!(parse("s+ctrl").unwrap_err().contains("not a modifier"));
        assert!(parse("ctrl++s").unwrap_err().contains("empty part"));
        assert!(parse("win+r").unwrap_err().contains("not a modifier"));
    }

    #[test]
    fn ctrl_chord_is_plain_key_messages() {
        let m = parse("ctrl+s").unwrap().messages(|vk| vk & 0x7F);
        let kinds: Vec<(u32, usize)> = m.iter().map(|(k, v, _)| (*k, *v)).collect();
        assert_eq!(
            kinds,
            vec![
                (WM_KEYDOWN, 0x11),
                (WM_KEYDOWN, 0x53),
                (WM_KEYUP, 0x53),
                (WM_KEYUP, 0x11)
            ]
        );
        // No Alt context bit on WM_KEY*; releases carry previous-state and transition.
        assert_eq!(m[1].2 as u32, 1 | (0x53 << 16));
        assert_eq!(m[2].2 as u32, 1 | (0x53 << 16) | (1 << 30) | (1 << 31));
    }

    #[test]
    fn alt_chord_is_sys_key_messages_with_the_alt_bit() {
        let c = parse("alt+f4").unwrap();
        let m = c.messages(|_| 0);
        let kinds: Vec<(u32, usize)> = m.iter().map(|(k, v, _)| (*k, *v)).collect();
        assert_eq!(
            kinds,
            vec![
                (WM_SYSKEYDOWN, 0x12),
                (WM_SYSKEYDOWN, 0x73),
                (WM_SYSKEYUP, 0x73),
                (WM_SYSKEYUP, 0x12)
            ]
        );
        let alt_bit = |l: isize| (l as u32) & (1 << 29) != 0;
        assert!(alt_bit(m[0].2) && alt_bit(m[1].2) && alt_bit(m[2].2));
        assert!(!alt_bit(m[3].2), "Alt itself released");
        assert_eq!(c.held(), vec![VK_MENU, VK_LMENU]);
    }

    #[test]
    fn alt_alone_is_a_tap_of_sys_key_messages() {
        let c = parse("Alt").unwrap();
        assert!(c.is_alt_tap() && !c.has_modifiers() && !c.sys());
        let m = c.messages(|_| 0x38);
        assert_eq!(
            m.iter().map(|(k, v, _)| (*k, *v)).collect::<Vec<_>>(),
            vec![(WM_SYSKEYDOWN, 0x12), (WM_SYSKEYUP, 0x12)]
        );
        assert_eq!(m[0].2 as u32, 1 | (0x38 << 16) | (1 << 29));
        assert_eq!(m[1].2 as u32, 1 | (0x38 << 16) | (1 << 30) | (1 << 31));
        assert_eq!(c.strokes(), (vec![(0x12, true)], vec![(0x12, false)]));
        assert!(c.held().is_empty());
        for bad in ["ctrl+alt", "shift+alt", "alt+alt", "ctrl+menu"] {
            assert!(parse(bad).unwrap_err().contains("only alone"), "{bad}");
        }
        assert!(parse("alt+h").unwrap().sys(), "alt+key stays a chord");
    }

    #[test]
    fn strokes_press_modifiers_first_and_release_them_last() {
        let (press, release) = parse("ctrl+shift+e").unwrap().strokes();
        assert_eq!(press, vec![(0x11, true), (0x10, true), (0x45, true)]);
        assert_eq!(release, vec![(0x45, false), (0x10, false), (0x11, false)]);
        let (press, release) = parse("a").unwrap().strokes();
        assert_eq!((press, release), (vec![(0x41, true)], vec![(0x41, false)]));
    }

    #[test]
    fn navigation_keys_are_extended() {
        let m = parse("shift+end").unwrap().messages(|_| 0);
        assert!((m[1].2 as u32) & (1 << 24) != 0);
        assert!((m[0].2 as u32) & (1 << 24) == 0, "shift is not extended");
        assert!(!extended(0x53));
    }
}
