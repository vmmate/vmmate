//! In-flight paste assembly and clipboard freshness tracking for the input pump (`pump.rs`).
//! Plain Rust, no Windows calls.

use crate::inputwire::{Input, PASTE_MAX};

/// What the pump should do after feeding one decoded record to [`Paste::take`].
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    None,
    /// Note Windows' current clipboard sequence number ([`Paste::marked`]).
    Mark,
    /// Put these UTF-16 code units on the Windows clipboard if [`Paste::may_set`] still holds.
    Set(Vec<u16>),
}

/// Assembles Mac-to-Windows pasted text from `inputwire` records and remembers Windows'
/// clipboard sequence number from the last `ClipMark` or successful paste.
#[derive(Debug, Default)]
pub struct Paste {
    text: Option<(usize, Vec<u16>)>,
    mark: Option<u32>,
}

impl Paste {
    /// Feed one decoded `inputwire` record. Any non-paste record, or a malformed or oversized
    /// paste sequence, drops an unfinished paste.
    pub fn take(&mut self, r: &Input) -> Step {
        match *r {
            Input::ClipMark => {
                self.text = None;
                Step::Mark
            }
            Input::PasteBegin { units } => {
                let expected = units as usize;
                if (1..=PASTE_MAX).contains(&expected) {
                    self.text = Some((expected, Vec::with_capacity(expected.min(4096))));
                } else {
                    self.text = None;
                }
                Step::None
            }
            Input::PasteText { n, units } => {
                let n = usize::from(n);
                if !(1..=units.len()).contains(&n) {
                    self.text = None;
                } else if let Some((expected, buf)) = &mut self.text {
                    if buf.len().saturating_add(n) > *expected {
                        self.text = None;
                    } else {
                        buf.extend_from_slice(&units[..n]);
                    }
                }
                Step::None
            }
            Input::PasteEnd { units } => match self.text.take() {
                Some((expected, buf)) if expected == units as usize && buf.len() == expected => {
                    Step::Set(buf)
                }
                _ => Step::None,
            },
            _ => {
                self.text = None;
                Step::None
            }
        }
    }

    /// Record Windows' clipboard sequence number at a `ClipMark` or after a successful set.
    pub fn marked(&mut self, seq: u32) {
        self.mark = Some(seq);
    }

    /// True only when Windows' clipboard sequence number still matches the last mark.
    pub fn may_set(&self, seq: u32) -> bool {
        self.mark == Some(seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(slice: &[u16]) -> Input {
        let mut units = [0u16; 6];
        units[..slice.len()].copy_from_slice(slice);
        Input::PasteText {
            n: slice.len() as u8,
            units,
        }
    }

    fn feed_text(p: &mut Paste, text: &[u16]) -> Step {
        assert_eq!(
            p.take(&Input::PasteBegin {
                units: text.len() as u32
            }),
            Step::None
        );
        for c in text.chunks(6) {
            assert_eq!(p.take(&chunk(c)), Step::None);
        }
        p.take(&Input::PasteEnd {
            units: text.len() as u32,
        })
    }

    #[test]
    fn whole_text_one_unit_and_paste_max() {
        let mut p = Paste::default();
        let hello: Vec<u16> = "hello, world!\r\n".encode_utf16().collect();
        assert_eq!(feed_text(&mut p, &hello), Step::Set(hello));

        let one = vec![0x0041u16];
        assert_eq!(feed_text(&mut p, &one), Step::Set(one));

        let max = vec![b'x' as u16; PASTE_MAX];
        assert_eq!(feed_text(&mut p, &max), Step::Set(max));
    }

    #[test]
    fn short_long_and_mismatched_end_drop_text() {
        let mut p = Paste::default();
        // Short: 3 announced, 2 sent.
        assert_eq!(p.take(&Input::PasteBegin { units: 3 }), Step::None);
        assert_eq!(p.take(&chunk(&[1, 2])), Step::None);
        assert_eq!(p.take(&Input::PasteEnd { units: 3 }), Step::None);

        // Long: 3 announced, 4 sent -> dropped whole.
        assert_eq!(p.take(&Input::PasteBegin { units: 3 }), Step::None);
        assert_eq!(p.take(&chunk(&[1, 2, 3, 4])), Step::None);
        assert_eq!(p.take(&Input::PasteEnd { units: 3 }), Step::None);
        assert_eq!(p.take(&Input::PasteEnd { units: 4 }), Step::None);

        // Mismatched PasteEnd count.
        assert_eq!(p.take(&Input::PasteBegin { units: 2 }), Step::None);
        assert_eq!(p.take(&chunk(&[1, 2])), Step::None);
        assert_eq!(p.take(&Input::PasteEnd { units: 3 }), Step::None);
    }

    #[test]
    fn missing_end_new_begin_and_key_in_middle() {
        let mut p = Paste::default();
        // Missing end never produces Set.
        assert_eq!(p.take(&Input::PasteBegin { units: 2 }), Step::None);
        assert_eq!(p.take(&chunk(&[1, 2])), Step::None);

        // New begin in the middle drops the unfinished one and completes the new one.
        assert_eq!(p.take(&Input::PasteBegin { units: 3 }), Step::None);
        assert_eq!(p.take(&chunk(&[7, 8, 9])), Step::None);
        assert_eq!(
            p.take(&Input::PasteEnd { units: 3 }),
            Step::Set(vec![7, 8, 9])
        );

        // A key record in the middle drops the unfinished paste.
        assert_eq!(p.take(&Input::PasteBegin { units: 2 }), Step::None);
        assert_eq!(p.take(&chunk(&[1])), Step::None);
        assert_eq!(
            p.take(&Input::Key {
                vk: 0x41,
                down: true,
                extended: false,
            }),
            Step::None
        );
        assert_eq!(p.take(&chunk(&[2])), Step::None);
        assert_eq!(p.take(&Input::PasteEnd { units: 2 }), Step::None);

        // ClipMark in the middle drops the unfinished paste and returns Mark.
        assert_eq!(p.take(&Input::PasteBegin { units: 2 }), Step::None);
        assert_eq!(p.take(&chunk(&[1])), Step::None);
        assert_eq!(p.take(&Input::ClipMark), Step::Mark);
        assert_eq!(p.take(&chunk(&[2])), Step::None);
        assert_eq!(p.take(&Input::PasteEnd { units: 2 }), Step::None);
    }

    #[test]
    fn mark_windows_copy_and_second_paste() {
        let mut p = Paste::default();
        // No mark yet: never allowed.
        assert!(!p.may_set(0));
        assert!(!p.may_set(1));
        assert!(!p.may_set(u32::MAX));

        // ClipMark records the current Windows sequence number.
        assert_eq!(p.take(&Input::ClipMark), Step::Mark);
        p.marked(10);
        assert!(p.may_set(10));

        // Windows copy after the mark advances the sequence number: Mac paste does not overwrite.
        assert!(!p.may_set(11));

        // After a successful paste sets Windows' clipboard (seq becomes 11), re-marking lets a
        // second Command-V work too.
        p.marked(11);
        assert!(!p.may_set(10));
        assert!(p.may_set(11));
        assert!(!p.may_set(12));
    }

    #[test]
    fn ctrl_v_keys_alone_never_give_mark_or_set() {
        let mut p = Paste::default();
        for rec in [
            Input::Activate { hwnd: 0x100 },
            Input::Key {
                vk: 0x11,
                down: true,
                extended: false,
            },
            Input::Key {
                vk: 0x56,
                down: true,
                extended: false,
            },
            Input::Key {
                vk: 0x56,
                down: false,
                extended: false,
            },
            Input::Key {
                vk: 0x11,
                down: false,
                extended: false,
            },
        ] {
            assert_eq!(p.take(&rec), Step::None);
        }
        assert!(!p.may_set(0));
    }
}
