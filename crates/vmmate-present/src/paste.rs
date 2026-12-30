//! Mac-to-Windows paste text preparation, wire framing, and pasteboard change tracking.
//! Plain Rust, no AppKit calls (tested on any host).

use crate::inputwire::{Input, PASTE_MAX, RECORD};

/// Normalize UTF-16 clipboard text for Windows (`CF_UNICODETEXT`): stop at the first NUL and turn
/// every line end (`CR LF`, `CR`, `LF`) into `CR LF`. Returns `None` if the input exceeds
/// [`PASTE_MAX`] before converting, if the result is empty, or if the result exceeds [`PASTE_MAX`].
pub fn text(units: &[u16]) -> Option<Vec<u16>> {
    if units.len() > PASTE_MAX {
        return None;
    }
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    let units = &units[..end];
    if units.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        match units[i] {
            0x0D => {
                if out.len() + 2 > PASTE_MAX {
                    return None;
                }
                out.push(0x0D);
                out.push(0x0A);
                if units.get(i + 1) == Some(&0x0A) {
                    i += 1;
                }
            }
            0x0A => {
                if out.len() + 2 > PASTE_MAX {
                    return None;
                }
                out.push(0x0D);
                out.push(0x0A);
            }
            u => {
                if out.len() + 1 > PASTE_MAX {
                    return None;
                }
                out.push(u);
            }
        }
        i += 1;
    }
    Some(out)
}

/// Encode `text` as a `PasteBegin`, one or more `PasteText`, and `PasteEnd` sequence of
/// `inputwire` bytes. Returns empty if `text` is empty or longer than [`PASTE_MAX`].
pub fn records(text: &[u16]) -> Vec<u8> {
    if text.is_empty() || text.len() > PASTE_MAX {
        return Vec::new();
    }
    let count = 2 + text.len().div_ceil(6);
    let mut out = Vec::with_capacity(count * RECORD);
    let len = text.len() as u32;
    out.extend_from_slice(&Input::PasteBegin { units: len }.encode());
    for chunk in text.chunks(6) {
        let mut units = [0u16; 6];
        units[..chunk.len()].copy_from_slice(chunk);
        out.extend_from_slice(
            &Input::PasteText {
                n: chunk.len() as u8,
                units,
            }
            .encode(),
        );
    }
    out.extend_from_slice(&Input::PasteEnd { units: len }.encode());
    out
}

/// Return, Enter and Space choose the item in an open menu, with Command down as well: a click,
/// not Command-V.
pub const MENU_KEYS: [u16; 3] = [36, 76, 49];

/// What Edit > Paste does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Action {
    /// Read the Mac clipboard and send its text.
    pub read: bool,
    /// Send Ctrl+V.
    pub key: bool,
}

/// `on` is the switch; `command_key` is None for a click on the menu item, else whether the
/// Command-V press repeats. A held key pastes again what the first press brought.
pub fn action(on: bool, command_key: Option<bool>) -> Action {
    Action {
        read: on && command_key != Some(true),
        key: on,
    }
}

/// Tracks the last seen `NSPasteboard.changeCount`.
#[derive(Debug, Default)]
pub struct Seen(Option<isize>);

impl Seen {
    /// True the first time and whenever `count` differs from the last seen value.
    pub fn changed(&mut self, count: isize) -> bool {
        if self.0 == Some(count) {
            false
        } else {
            self.0 = Some(count);
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16s(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn text_normalizes_line_ends_and_stops_at_nul() {
        assert_eq!(text(&[]), None);
        assert_eq!(text(&[0]), None);
        assert_eq!(text(&[0, b'a' as u16]), None);
        assert_eq!(text(&[b'a' as u16, 0, b'b' as u16]), Some(u16s("a")));
        assert_eq!(
            text(&u16s("a\nb\r\nc\rd\r\r\n\n")),
            Some(u16s("a\r\nb\r\nc\r\nd\r\n\r\n\r\n"))
        );
        // Surrogate pairs and non-ASCII are kept intact.
        let emoji = u16s("é😀\n");
        assert_eq!(text(&emoji), Some(u16s("é😀\r\n")));
    }

    #[test]
    fn text_enforces_paste_max_without_truncation() {
        let exact = vec![b'a' as u16; PASTE_MAX];
        assert_eq!(text(&exact).as_deref(), Some(exact.as_slice()));

        // Over PASTE_MAX is refused before scanning/converting, even with an early NUL.
        let mut over_with_nul = vec![b'a' as u16; PASTE_MAX + 1];
        over_with_nul[1] = 0;
        assert_eq!(text(&over_with_nul), None);

        // Input within PASTE_MAX that grows past PASTE_MAX after LF -> CRLF returns None.
        let mut grows_over = vec![b'a' as u16; PASTE_MAX];
        grows_over[0] = 0x0A;
        assert_eq!(text(&grows_over), None);

        // Input that reaches exactly PASTE_MAX after expansion succeeds.
        let mut grows_exact = vec![b'a' as u16; PASTE_MAX - 1];
        grows_exact[0] = 0x0A;
        let out = text(&grows_exact).unwrap();
        assert_eq!(out.len(), PASTE_MAX);
        assert_eq!(&out[..2], &[0x0D, 0x0A]);
    }

    #[test]
    fn records_encode_and_decode_round_trip() {
        assert!(records(&[]).is_empty());
        let over = vec![b'a' as u16; PASTE_MAX + 1];
        assert!(records(&over).is_empty());

        for sample in [
            u16s("A"),
            u16s("123456"),
            u16s("1234567"),
            u16s("hello\r\né😀!"),
        ] {
            let bytes = records(&sample);
            assert_eq!(bytes.len() % RECORD, 0);
            let mut decoded = Vec::new();
            for r in bytes.as_chunks::<RECORD>().0 {
                decoded.push(Input::decode(r).expect("every paste record must decode"));
            }
            assert_eq!(
                decoded.first(),
                Some(&Input::PasteBegin {
                    units: sample.len() as u32
                })
            );
            assert_eq!(
                decoded.last(),
                Some(&Input::PasteEnd {
                    units: sample.len() as u32
                })
            );
            let mut reassembled = Vec::new();
            for rec in &decoded[1..decoded.len() - 1] {
                match *rec {
                    Input::PasteText { n, units } => {
                        reassembled.extend_from_slice(&units[..usize::from(n)]);
                    }
                    other => panic!("unexpected record {other:?}"),
                }
            }
            assert_eq!(reassembled, sample);
        }
    }

    #[test]
    fn only_a_first_press_or_a_click_reads_and_off_does_nothing() {
        let does = |read, key| Action { read, key };
        assert_eq!(action(true, Some(false)), does(true, true));
        assert_eq!(action(true, Some(true)), does(false, true));
        assert_eq!(action(true, None), does(true, true));
        for pressed in [Some(false), Some(true), None] {
            assert_eq!(action(false, pressed), does(false, false));
        }
    }

    #[test]
    fn seen_tracks_change_count() {
        let mut s = Seen::default();
        assert!(s.changed(0));
        assert!(!s.changed(0));
        assert!(s.changed(1));
        assert!(!s.changed(1));
        assert!(s.changed(-1));
        assert!(!s.changed(-1));
    }
}
