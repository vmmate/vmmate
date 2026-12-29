//! BLIND (`VMMATE_TBDR_BLIND`, block TBDR-PIXEL): depth and stencil aspects of a render pass
//! that no draw of the pass touches are neither loaded into tile memory nor stored back.
//!
//! D3D has no load or store actions, so every pass that keeps a depth/stencil view bound loads
//! and stores both aspects, and D24S8 lives in Depth32Float_Stencil8 on Apple GPUs: a 1 B/px
//! stencil plane that moves with every depth pass even when the title never enables stencil.
//! A post or lighting pass that keeps the depth view bound with depth testing off moves the
//! whole depth aspect for nothing.
//!
//! The policy learns, per pass signature (its attachment textures) and per occurrence of that
//! signature within a frame, whether any draw of the pass touched each aspect (depth: a test
//! other than Always, or depth writes; stencil: the stencil test on). After [`MIN_STREAK`]
//! consecutive frames untouched, the aspect is predicted *blind*: the executor loads it
//! DontCare and stores it DontCare, so its memory is never read or written by that encoder.
//! The prediction is exact, not speculative: the texture's memory keeps the contents it had,
//! and a draw that touches a blind aspect first ends the encoder (blind aspects store nothing)
//! and reopens the pass with a real Load ([`Policy::touch`] says which aspects). A texture
//! whose predictions split its passes [`MAX_SPLITS`] times is never predicted again.
//!
//! Pure policy: identities are opaque `u64`s chosen by the caller (tested on every host). The
//! executor (vmmate-gpu tbdr.rs) feeds it passes and draws in D3D order and applies it.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

/// The depth aspect (bit of an aspect mask).
pub const DEPTH: u8 = 1;
/// The stencil aspect.
pub const STENCIL: u8 = 2;
/// Consecutive frames an aspect must have been untouched before it is predicted blind.
pub const MIN_STREAK: u8 = 2;
/// Splits (a draw touching a blind aspect) before a texture is never predicted again.
pub const MAX_SPLITS: u8 = 4;
/// Pass signatures learned at once (more: unlearned, never predicted).
pub const MAX_SIGS: usize = 1024;
/// Occurrences of one signature per frame that are learned (later ones are never predicted).
pub const MAX_ORDINALS: usize = 16;

/// `VMMATE_TBDR_BLIND`: `0`/`off` is the kill switch, anything else (or unset) is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    On,
}

impl Mode {
    pub fn parse(v: Option<&str>) -> Mode {
        match v.map(str::trim) {
            Some("0" | "off") => Mode::Off,
            _ => Mode::On,
        }
    }
}

/// Counters since the last [`Policy::take_stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Aspects opened blind (each is a load and a store avoided).
    pub blind: u64,
    /// Encoders ended early because a draw touched a blind aspect.
    pub splits: u64,
}

#[derive(Default)]
struct Sig {
    /// Per occurrence in the frame: consecutive untouched frames of depth and stencil.
    streak: Vec<[u8; 2]>,
    /// Occurrences seen this frame.
    ordinal: u16,
}

#[derive(Clone, Copy)]
struct Current {
    sig: u64,
    k: u16,
    touched: u8,
}

/// The policy of one executor (see the module docs).
pub struct Policy {
    pub mode: Mode,
    sigs: BTreeMap<u64, Sig>,
    parent_sigs: BTreeMap<u64, Vec<u64>>,
    splits: BTreeMap<u64, u8>,
    capped: BTreeSet<u64>,
    current: Option<Current>,
    stats: Stats,
}

impl Policy {
    pub fn new(mode: Mode) -> Policy {
        Policy {
            mode,
            sigs: BTreeMap::new(),
            parent_sigs: BTreeMap::new(),
            splits: BTreeMap::new(),
            capped: BTreeSet::new(),
            current: None,
            stats: Stats::default(),
        }
    }

    /// A pass with depth/stencil texture `parent` and signature `sig` begins (every D3D pass,
    /// merged into the open encoder or not; the previous one ends here if [`Self::end_pass`]
    /// was not called). Returns the aspects predicted blind; the caller applies them only to
    /// aspects it loads with Load in a new encoder (a merged pass keeps its encoder's).
    pub fn begin_pass(&mut self, sig: u64, parent: u64) -> u8 {
        self.end_pass();
        if self.mode == Mode::Off {
            return 0;
        }
        if !self.sigs.contains_key(&sig) && self.sigs.len() >= MAX_SIGS {
            return 0;
        }
        let s = self.sigs.entry(sig).or_default();
        let ps = self.parent_sigs.entry(parent).or_default();
        if !ps.contains(&sig) {
            ps.push(sig);
        }
        let k = s.ordinal;
        s.ordinal = s.ordinal.saturating_add(1);
        self.current = Some(Current { sig, k, touched: 0 });
        if self.capped.contains(&parent) {
            return 0;
        }
        let Some(st) = s.streak.get(usize::from(k)) else {
            return 0;
        };
        let mut blind = 0;
        if st[0] >= MIN_STREAK {
            blind |= DEPTH;
        }
        if st[1] >= MIN_STREAK {
            blind |= STENCIL;
        }
        blind
    }

    /// A draw of the current pass touches `aspects`; `blind` is the open encoder's blind set.
    /// Returns the blind aspects it touches: the caller ends the encoder, reopens the pass
    /// loading them, and calls [`Self::split`].
    pub fn touch(&mut self, aspects: u8, blind: u8) -> u8 {
        if let Some(c) = self.current.as_mut() {
            c.touched |= aspects;
        }
        aspects & blind
    }

    /// The open encoder was ended because a draw touched blind aspects of `parent`.
    pub fn split(&mut self, parent: u64) {
        self.stats.splits += 1;
        let n = self.splits.entry(parent).or_insert(0);
        *n = n.saturating_add(1);
        if *n >= MAX_SPLITS {
            self.capped.insert(parent);
        }
    }

    /// `n` aspects were opened blind (counted).
    pub fn opened_blind(&mut self, n: u64) {
        self.stats.blind += n;
    }

    /// The current pass ended: what its draws touched is learned.
    pub fn end_pass(&mut self) {
        let Some(c) = self.current.take() else {
            return;
        };
        let Some(s) = self.sigs.get_mut(&c.sig) else {
            return;
        };
        let k = usize::from(c.k);
        if k >= MAX_ORDINALS {
            return;
        }
        if k >= s.streak.len() {
            s.streak.resize(k + 1, [0, 0]);
        }
        let st = &mut s.streak[k];
        for (i, bit) in [DEPTH, STENCIL].into_iter().enumerate() {
            st[i] = if c.touched & bit != 0 {
                0
            } else {
                st[i].saturating_add(1)
            };
        }
    }

    /// A frame ended (Present).
    pub fn frame(&mut self) {
        self.end_pass();
        for s in self.sigs.values_mut() {
            s.ordinal = 0;
        }
    }

    /// `parent` is gone (or its identity was reused): its split count, cap, and learned pass
    /// signatures are dropped so a new texture at the same address starts fresh and `MAX_SIGS`
    /// capacity is reclaimed.
    pub fn forget(&mut self, parent: u64) {
        self.splits.remove(&parent);
        self.capped.remove(&parent);
        if let Some(sigs) = self.parent_sigs.remove(&parent) {
            for sig in sigs {
                self.sigs.remove(&sig);
                if self.current.is_some_and(|c| c.sig == sig) {
                    self.current = None;
                }
            }
        }
    }

    /// The counters since the last call.
    pub fn take_stats(&mut self) -> Stats {
        core::mem::take(&mut self.stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_of(p: &mut Policy, sig: u64, touched: u8) -> u8 {
        let b = p.begin_pass(sig, 7);
        if touched != 0 {
            p.touch(touched, 0);
        }
        p.end_pass();
        p.frame();
        b
    }

    #[test]
    fn modes() {
        assert_eq!(Mode::parse(None), Mode::On);
        assert_eq!(Mode::parse(Some("1")), Mode::On);
        assert_eq!(Mode::parse(Some("0")), Mode::Off);
        assert_eq!(Mode::parse(Some(" off ")), Mode::Off);
    }

    #[test]
    fn untouched_aspects_turn_blind_after_two_frames() {
        let mut p = Policy::new(Mode::On);
        assert_eq!(frame_of(&mut p, 1, DEPTH), 0);
        assert_eq!(frame_of(&mut p, 1, DEPTH), 0);
        assert_eq!(
            frame_of(&mut p, 1, DEPTH),
            STENCIL,
            "stencil untouched twice"
        );
        assert_eq!(frame_of(&mut p, 1, 0), STENCIL, "depth touched last frame");
        assert_eq!(frame_of(&mut p, 1, 0), STENCIL);
        assert_eq!(frame_of(&mut p, 1, 0), DEPTH | STENCIL);
    }

    #[test]
    fn off_predicts_nothing() {
        let mut p = Policy::new(Mode::Off);
        for _ in 0..5 {
            assert_eq!(frame_of(&mut p, 1, 0), 0);
        }
    }

    #[test]
    fn a_touch_resets_the_streak_and_reports_blind_aspects() {
        let mut p = Policy::new(Mode::On);
        for _ in 0..2 {
            frame_of(&mut p, 1, 0);
        }
        let b = p.begin_pass(1, 7);
        assert_eq!(b, DEPTH | STENCIL);
        assert_eq!(p.touch(STENCIL, b), STENCIL);
        p.split(7);
        p.end_pass();
        p.frame();
        assert_eq!(p.begin_pass(1, 7), DEPTH, "stencil relearns");
        assert_eq!(p.take_stats().splits, 1);
    }

    #[test]
    fn occurrences_of_a_signature_learn_apart() {
        let mut p = Policy::new(Mode::On);
        for _ in 0..3 {
            p.begin_pass(1, 7);
            p.end_pass();
            p.begin_pass(1, 7);
            p.touch(STENCIL, 0);
            p.end_pass();
            p.frame();
        }
        assert_eq!(p.begin_pass(1, 7), DEPTH | STENCIL);
        assert_eq!(p.begin_pass(1, 7), DEPTH, "the second pass enables stencil");
    }

    #[test]
    fn signatures_learn_apart() {
        let mut p = Policy::new(Mode::On);
        for _ in 0..3 {
            p.begin_pass(1, 7);
            p.begin_pass(2, 7);
            p.touch(DEPTH | STENCIL, 0);
            p.frame();
        }
        assert_eq!(p.begin_pass(1, 7), DEPTH | STENCIL);
        assert_eq!(p.begin_pass(2, 7), 0);
    }

    #[test]
    fn a_texture_that_keeps_splitting_stops_predicting() {
        let mut p = Policy::new(Mode::On);
        for _ in 0..2 {
            frame_of(&mut p, 1, 0);
        }
        for i in 0..MAX_SPLITS {
            // untouched twice more, then a touch: a split each time
            frame_of(&mut p, 1, 0);
            frame_of(&mut p, 1, 0);
            let b = p.begin_pass(1, 7);
            assert_eq!(b, DEPTH | STENCIL, "split {i}");
            assert_ne!(p.touch(DEPTH, b), 0);
            p.split(7);
            p.frame();
        }
        for _ in 0..4 {
            assert_eq!(frame_of(&mut p, 1, 0), 0, "capped");
        }
        p.forget(7);
        assert_eq!(frame_of(&mut p, 1, 0), 0, "stale streak dropped on forget");
        assert_eq!(frame_of(&mut p, 1, 0), 0, "relearns from zero");
        assert_ne!(frame_of(&mut p, 1, 0), 0, "a new texture at that address");
    }

    #[test]
    fn learning_stops_past_the_ordinal_and_signature_caps() {
        let mut p = Policy::new(Mode::On);
        for _ in 0..3 {
            for _ in 0..MAX_ORDINALS + 2 {
                p.begin_pass(1, 7);
            }
            p.frame();
        }
        let got: Vec<u8> = (0..MAX_ORDINALS + 2).map(|_| p.begin_pass(1, 7)).collect();
        assert!(got[..MAX_ORDINALS].iter().all(|&b| b == DEPTH | STENCIL));
        assert!(got[MAX_ORDINALS..].iter().all(|&b| b == 0));
        let mut q = Policy::new(Mode::On);
        for _ in 0..3 {
            for s in 0..MAX_SIGS as u64 + 1 {
                q.begin_pass(s, 7);
            }
            q.frame();
        }
        assert_eq!(q.begin_pass(MAX_SIGS as u64, 7), 0);
        assert_eq!(q.begin_pass(0, 7), DEPTH | STENCIL);
    }

    #[test]
    fn stats_count_blind_aspects_and_splits() {
        let mut p = Policy::new(Mode::On);
        p.opened_blind(2);
        p.split(9);
        assert_eq!(
            p.take_stats(),
            Stats {
                blind: 2,
                splits: 1
            }
        );
        assert_eq!(p.take_stats(), Stats::default());
    }

    #[test]
    fn a_forgotten_texture_is_not_capped() {
        let mut p = Policy::new(Mode::On);
        for _ in 0..MIN_STREAK {
            frame_of(&mut p, 1, 0);
        }
        for _ in 0..MAX_SPLITS {
            frame_of(&mut p, 1, 0);
            frame_of(&mut p, 1, 0);
            let b = p.begin_pass(1, 7);
            assert_eq!(b, DEPTH | STENCIL);
            let _ = p.touch(DEPTH, b);
            p.split(7);
            p.frame();
        }
        assert_eq!(frame_of(&mut p, 1, 0), 0, "capped before forget");
        p.forget(7);
        for _ in 0..MIN_STREAK {
            frame_of(&mut p, 2, 0);
        }
        assert_eq!(
            frame_of(&mut p, 2, 0),
            DEPTH | STENCIL,
            "forgotten texture id is no longer capped"
        );
    }

    #[test]
    fn forget_evicts_sigs_and_frees_sig_cap() {
        let mut p = Policy::new(Mode::On);
        for _ in 0..MIN_STREAK {
            frame_of(&mut p, 1, 0);
        }
        assert_eq!(p.begin_pass(1, 7), DEPTH | STENCIL);
        p.frame();
        // Reusing pointer id 7 with the SAME sig 1 must not inherit the dead texture's streak.
        p.forget(7);
        assert_eq!(
            p.begin_pass(1, 7),
            0,
            "forgotten parent must evict its signature streak"
        );
        p.frame();

        // Filling MAX_SIGS and forgetting those parents must free capacity for new signatures.
        let mut q = Policy::new(Mode::On);
        for i in 0..MAX_SIGS as u64 {
            q.begin_pass(1000 + i, 100 + i);
            q.end_pass();
        }
        q.frame();
        for i in 0..MAX_SIGS as u64 {
            q.forget(100 + i);
        }
        for _ in 0..MIN_STREAK {
            q.begin_pass(9999, 999);
            q.frame();
        }
        assert_eq!(
            q.begin_pass(9999, 999),
            DEPTH | STENCIL,
            "forgetting dead parents must free MAX_SIGS capacity"
        );
    }
}
