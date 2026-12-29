//! Loop-budget hits of compute shaders. A translated compute kernel whose loops spend
//! the per-thread loop budget (`vmmate_dxbc::msl::loop_budget_head`) adds 1 to its hit word, with
//! one relaxed atomic, for each thread whose budget ran out. Every such shader gets a word of one
//! shared, untracked buffer at its first dispatch; the dispatch sends the word's GPU address in the
//! sizes table at `UAV_SIZES_SLOT` (words `LOOP_HITS_WORD` and the next) and declares the buffer
//! to the encoder (`useResources`, with the table). As command buffers retire the executor reads
//! the words, so a cut loop is never a silent wrong render: each shader's first hit is logged once
//! (engine.log), and every thread cut counts in `Stats::loop_budget_hits` and the boundary column
//! `LOOP_BUDGET_HITS`. Vertex, pixel, geometry and tessellation functions keep the budget without
//! a report (the translators emit none there).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

use vmmate_dxbc::msl::LOOP_HITS_WORD;
use vmmate_gpucmd::manifest::ShaderRef;
use vmmate_metal::{Buffer, Device};

/// Hit words in the buffer (16 KiB): shaders past the first `WORDS - 1` share the last one.
const WORDS: usize = 4096;

/// Bytes of a reporting kernel's sizes table: the 16 byte sizes, then its hit word's address.
pub(crate) const TABLE_BYTES: usize = (LOOP_HITS_WORD as usize + 2) * 4;

const _: () = assert!(LOOP_HITS_WORD as usize == crate::bind::RAW_UAV_SLOTS);

/// The sizes table of a reporting kernel: `sizes` (the slot model's byte sizes), then `addr`.
pub(crate) fn table(sizes: &[u8; LOOP_HITS_WORD as usize * 4], addr: u64) -> [u8; TABLE_BYTES] {
    let mut t = [0; TABLE_BYTES];
    t[..sizes.len()].copy_from_slice(sizes);
    t[sizes.len()..].copy_from_slice(&addr.to_le_bytes());
    t
}

/// One hit word: its shader (None: the shared last word), the count read last, and whether a
/// hit was logged.
struct Word {
    shader: Option<ShaderRef>,
    seen: u32,
    logged: bool,
}

#[derive(Default)]
pub(crate) struct LoopHits {
    /// Made at the first reporting dispatch (`WORDS` words, zero-filled).
    buffer: Option<Buffer>,
    ids: HashMap<ShaderRef, usize>,
    words: Vec<Word>,
    /// The completed serial the words were last read at.
    read_at: u64,
}

impl LoopHits {
    /// The index of `s`'s word: its first dispatch takes the next free one, or shares the last.
    fn id(&mut self, s: ShaderRef) -> usize {
        if let Some(&i) = self.ids.get(&s) {
            return i;
        }
        let i = self.words.len().min(WORDS - 1);
        match self.words.get_mut(i) {
            Some(w) => w.shader = None,
            None => self.words.push(Word {
                shader: Some(s),
                seen: 0,
                logged: false,
            }),
        }
        self.ids.insert(s, i);
        i
    }

    /// The buffer to declare for a dispatch of `s` and the GPU address of its word (the buffer is
    /// made at the first call).
    pub(crate) fn word(&mut self, dev: &Device, s: ShaderRef) -> Result<(&Buffer, u64), String> {
        let i = self.id(s);
        if self.buffer.is_none() {
            self.buffer = Some(dev.new_buffer_untracked(WORDS * 4)?);
        }
        let b = self.buffer.as_ref().ok_or("no loop-hit buffer")?;
        Ok((b, b.gpu_address() + i as u64 * 4))
    }

    /// Reads the words when more command buffers completed (`completed`, from
    /// `Executor::retire`): logs each word's first hit and returns the threads cut since the last
    /// read.
    pub(crate) fn collect(&mut self, completed: u64) -> u64 {
        let Some(b) = &self.buffer else {
            return 0;
        };
        if completed == self.read_at {
            return 0;
        }
        self.read_at = completed;
        let base = b.contents().cast::<AtomicU32>();
        let (cut, lines) = self.scan(|i| {
            // SAFETY: the buffer holds WORDS 4-byte words (i < words.len() <= WORDS) of shared
            // memory that lives with `b`; the GPU only adds to them with atomics.
            unsafe { &*base.add(i) }.load(Ordering::Relaxed)
        });
        for l in lines {
            eprintln!("{l}");
        }
        cut
    }

    /// [`Self::collect`] over `read` (word index -> its count): the threads cut since the last
    /// read and the log lines of words whose first hit this is.
    fn scan(&mut self, read: impl Fn(usize) -> u32) -> (u64, Vec<String>) {
        let budget = vmmate_dxbc::msl::loop_budget();
        let mut cut = 0u64;
        let mut lines = Vec::new();
        for (i, w) in self.words.iter_mut().enumerate() {
            let now = read(i);
            let new = now.wrapping_sub(w.seen);
            w.seen = now;
            if new == 0 {
                continue;
            }
            cut += u64::from(new);
            if !w.logged {
                w.logged = true;
                let who = match w.shader {
                    Some(s) => format!("shader {:016x}", s.hash),
                    None => format!("a shader past the first {}", WORDS - 1),
                };
                lines.push(format!(
                    "vmmate-gpu: {who} hit the loop budget (VMMATE_SHADER_LOOP_BUDGET={budget}): its loops were cut"
                ));
            }
        }
        (cut, lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sref(hash: u64) -> ShaderRef {
        ShaderRef { hash, len: 4 }
    }

    #[test]
    fn shaders_get_their_own_words_and_the_overflow_shares_the_last() {
        let mut h = LoopHits::default();
        assert_eq!(h.id(sref(7)), 0);
        assert_eq!(h.id(sref(9)), 1);
        assert_eq!(h.id(sref(7)), 0, "a shader keeps its word");
        for k in 2..WORDS as u64 {
            assert_eq!(h.id(sref(100 + k)), k as usize);
        }
        assert_eq!(h.words.len(), WORDS);
        assert!(h.words[WORDS - 1].shader.is_some());
        assert_eq!(
            h.id(sref(1 << 40)),
            WORDS - 1,
            "past the buffer: the last word"
        );
        assert_eq!(h.words.len(), WORDS);
        assert!(
            h.words[WORDS - 1].shader.is_none(),
            "shared: no single shader"
        );
        assert_eq!(h.id(sref(1 << 41)), WORDS - 1);
    }

    #[test]
    fn the_table_is_the_sizes_then_the_word_address() {
        let mut sizes = [0u8; 64];
        for (i, b) in sizes.iter_mut().enumerate() {
            *b = i as u8;
        }
        let t = table(&sizes, 0x1122_3344_5566_7788);
        assert_eq!(TABLE_BYTES, 72);
        assert_eq!(&t[..64], &sizes[..]);
        // words 16-17: an 8-byte aligned little-endian device pointer
        assert_eq!(LOOP_HITS_WORD as usize * 4, 64);
        assert_eq!(
            u64::from_le_bytes(t[64..72].try_into().unwrap()),
            0x1122_3344_5566_7788
        );
    }

    #[test]
    fn each_shader_is_logged_once_and_every_cut_thread_counts() {
        let mut h = LoopHits::default();
        h.id(sref(0xabc));
        h.id(sref(0xdef));
        let mut counts = [0u32, 0];
        assert_eq!(h.scan(|i| counts[i]), (0, vec![]));
        counts[1] = 3;
        let (cut, lines) = h.scan(|i| counts[i]);
        assert_eq!(cut, 3);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("vmmate-gpu: shader 0000000000000def hit the loop budget"),
            "{}",
            lines[0]
        );
        assert!(lines[0].ends_with("its loops were cut"));
        counts[1] = 5;
        counts[0] = 1;
        let (cut, lines) = h.scan(|i| counts[i]);
        assert_eq!(cut, 3, "only what is new since the last read");
        assert_eq!(lines.len(), 1, "0xdef was logged already");
        assert!(lines[0].contains("shader 0000000000000abc"));
        assert_eq!(h.scan(|i| counts[i]), (0, vec![]));
        // a count wrapping past u32::MAX still counts what is new
        h.words[0].seen = u32::MAX;
        counts[0] = 1;
        assert_eq!(h.scan(|i| counts[i]).0, 2);
    }
}
