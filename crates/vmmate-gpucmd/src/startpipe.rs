//! Create-time pairing for start-up pipeline guesses (`VMMATE_STARTUP_PIPELINES=1`,
//! docs/designs/startup-pipelines.md): which vertex shader, pixel shader and input layout a D3D11 app
//! created together, so the executor can build their pipeline on a worker before the first draw.
//!
//! - An input layout belongs to the vertex shader whose bytecode is its signature blob (apps pass the
//!   vertex shader's blob to CreateInputLayout), else to the vertex shader of the current creation group.
//! - A creation group holds at most one vertex shader, one pixel shader and one layout; a second of any
//!   kind starts a new group. A vertex and a pixel shader of one group pair.
//! - A pair whose vertex shader may read inputs waits for its layout; one that reads none pairs alone.
//!
//! Each triple comes out once, at most `cap` in all. Pure and bounded: every map is emptied when it
//! reaches [`TRACKED`] entries, which only loses pairings.

use crate::manifest::ShaderRef;
use alloc::collections::{BTreeMap, BTreeSet};

/// Most guesses per executor.
pub const MAX_GUESSES: usize = 1024;
/// Most entries each map remembers.
const TRACKED: usize = 4096;

/// Shaders and layout by object id: the layout is None for a vertex shader that reads no input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Triple {
    pub vs: u32,
    pub ps: u32,
    pub layout: Option<u32>,
}

#[derive(Default)]
struct Group {
    vs: Option<u32>,
    ps: Option<u32>,
    /// The layout and whether its signature named no created vertex shader (it may join this group's).
    layout: Option<(u32, bool)>,
}

pub struct Pairing {
    group: Group,
    /// Vertex shader -> its layout.
    layouts: BTreeMap<u32, u32>,
    /// Vertex shaders by bytecode.
    by_ref: BTreeMap<ShaderRef, u32>,
    /// Layouts whose signature named no vertex shader created yet.
    early: BTreeMap<ShaderRef, u32>,
    /// Vertex shaders known to read no input.
    no_inputs: BTreeSet<u32>,
    /// Pairs waiting for their vertex shader's layout: vertex -> pixel shader.
    waiting: BTreeMap<u32, u32>,
    seen: BTreeSet<Triple>,
    cap: usize,
}

fn bounded<K: Ord, V>(m: &mut BTreeMap<K, V>, k: K, v: V) {
    if m.len() >= TRACKED && !m.contains_key(&k) {
        m.clear();
    }
    m.insert(k, v);
}

impl Pairing {
    /// At most `cap` triples (`MAX_GUESSES` for an executor).
    pub fn new(cap: usize) -> Pairing {
        Pairing {
            group: Group::default(),
            layouts: BTreeMap::new(),
            by_ref: BTreeMap::new(),
            early: BTreeMap::new(),
            no_inputs: BTreeSet::new(),
            waiting: BTreeMap::new(),
            seen: BTreeSet::new(),
            cap: cap.min(TRACKED),
        }
    }

    /// Triples given out so far.
    pub fn made(&self) -> usize {
        self.seen.len()
    }

    /// The app created vertex shader `id` from bytecode `sref`; `inputs`: whether it reads vertex
    /// inputs (None: not known yet, it is still translating).
    pub fn vertex(&mut self, id: u32, sref: ShaderRef, inputs: Option<bool>) -> Option<Triple> {
        if self.group.vs.is_some() {
            self.group = Group::default();
        }
        self.group.vs = Some(id);
        bounded(&mut self.by_ref, sref, id);
        if inputs == Some(false) {
            if self.no_inputs.len() >= TRACKED {
                self.no_inputs.clear();
            }
            self.no_inputs.insert(id);
        }
        let layout = match self.early.remove(&sref) {
            Some(l) => Some(l),
            None => self.group.layout.filter(|&(_, free)| free).map(|(l, _)| l),
        };
        if let Some(l) = layout {
            bounded(&mut self.layouts, id, l);
        }
        let ps = self.group.ps?;
        self.pair(id, ps)
    }

    /// The app created pixel shader `id`.
    pub fn pixel(&mut self, id: u32) -> Option<Triple> {
        if self.group.ps.is_some() {
            self.group = Group::default();
        }
        self.group.ps = Some(id);
        let vs = self.group.vs?;
        self.pair(vs, id)
    }

    /// The app created input layout `id` with signature blob `signature`.
    pub fn layout(&mut self, id: u32, signature: ShaderRef) -> Option<Triple> {
        if self.group.layout.is_some() {
            self.group = Group::default();
        }
        let named = self.by_ref.get(&signature).copied();
        self.group.layout = Some((id, named.is_none()));
        if let Some(vs) = named {
            return self.bind(vs, id);
        }
        bounded(&mut self.early, signature, id);
        let vs = self.group.vs.filter(|v| !self.layouts.contains_key(v))?;
        self.bind(vs, id)
    }

    fn bind(&mut self, vs: u32, layout: u32) -> Option<Triple> {
        bounded(&mut self.layouts, vs, layout);
        let ps = self.waiting.remove(&vs)?;
        self.emit(Triple {
            vs,
            ps,
            layout: Some(layout),
        })
    }

    fn pair(&mut self, vs: u32, ps: u32) -> Option<Triple> {
        if let Some(&l) = self.layouts.get(&vs) {
            return self.emit(Triple {
                vs,
                ps,
                layout: Some(l),
            });
        }
        if self.no_inputs.contains(&vs) {
            return self.emit(Triple {
                vs,
                ps,
                layout: None,
            });
        }
        bounded(&mut self.waiting, vs, ps);
        None
    }

    fn emit(&mut self, t: Triple) -> Option<Triple> {
        if self.seen.len() >= self.cap || !self.seen.insert(t) {
            return None;
        }
        Some(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn r(n: u64) -> ShaderRef {
        ShaderRef {
            hash: n,
            len: 100 + n as u32,
        }
    }

    fn t(vs: u32, ps: u32, layout: Option<u32>) -> Option<Triple> {
        Some(Triple { vs, ps, layout })
    }

    #[test]
    fn every_creation_order_of_a_triple_pairs() {
        // vertex shader, layout (its blob), pixel shader
        let mut p = Pairing::new(MAX_GUESSES);
        assert_eq!(p.vertex(1, r(1), None), None);
        assert_eq!(p.layout(2, r(1)), None);
        assert_eq!(p.pixel(3), t(1, 3, Some(2)));
        // vertex shader, pixel shader, layout
        let mut p = Pairing::new(MAX_GUESSES);
        assert_eq!(p.vertex(1, r(1), None), None);
        assert_eq!(p.pixel(3), None, "waits for the layout");
        assert_eq!(p.layout(2, r(1)), t(1, 3, Some(2)));
        // pixel shader first
        let mut p = Pairing::new(MAX_GUESSES);
        assert_eq!(p.pixel(3), None);
        assert_eq!(p.vertex(1, r(1), Some(true)), None);
        assert_eq!(p.layout(2, r(1)), t(1, 3, Some(2)));
        // the layout before its vertex shader, from the same blob
        let mut p = Pairing::new(MAX_GUESSES);
        assert_eq!(p.layout(2, r(1)), None);
        assert_eq!(p.vertex(1, r(1), None), None);
        assert_eq!(p.pixel(3), t(1, 3, Some(2)));
        // a stripped signature blob: the layout joins its group's vertex shader
        let mut p = Pairing::new(MAX_GUESSES);
        assert_eq!(p.vertex(1, r(1), None), None);
        assert_eq!(p.layout(2, r(99)), None);
        assert_eq!(p.pixel(3), t(1, 3, Some(2)));
    }

    #[test]
    fn a_layout_named_by_its_blob_beats_adjacency() {
        let mut p = Pairing::new(MAX_GUESSES);
        assert_eq!(p.vertex(1, r(1), None), None);
        assert_eq!(p.pixel(2), None);
        assert_eq!(p.vertex(3, r(3), None), None);
        assert_eq!(p.pixel(4), None);
        // created later, for the first vertex shader (its blob), in the second group
        assert_eq!(p.layout(5, r(1)), t(1, 2, Some(5)));
        assert_eq!(p.layout(6, r(3)), t(3, 4, Some(6)));
    }

    #[test]
    fn a_vertex_shader_without_inputs_pairs_alone_and_an_unknown_one_waits() {
        let mut p = Pairing::new(MAX_GUESSES);
        assert_eq!(p.vertex(1, r(1), Some(false)), None);
        assert_eq!(p.pixel(2), t(1, 2, None));
        assert_eq!(p.vertex(3, r(3), None), None);
        assert_eq!(p.pixel(4), None, "may read inputs: waits");
        assert_eq!(p.vertex(5, r(5), None), None);
        assert_eq!(p.pixel(6), None);
        assert_eq!(p.made(), 1);
    }

    #[test]
    fn each_triple_comes_out_once() {
        let mut p = Pairing::new(MAX_GUESSES);
        assert_eq!(p.vertex(1, r(1), Some(false)), None);
        assert_eq!(p.pixel(2), t(1, 2, None));
        // the same objects created again (or met again through a new group)
        assert_eq!(p.pixel(2), None);
        assert_eq!(p.vertex(1, r(1), Some(false)), None);
        assert_eq!(p.pixel(2), None);
        assert_eq!(p.made(), 1);
    }

    #[test]
    fn batches_pair_at_most_their_neighbours() {
        // all vertex shaders, then all pixel shaders: only the last vertex shader meets the first
        // pixel shader in one group
        let mut p = Pairing::new(MAX_GUESSES);
        let mut out = Vec::new();
        for i in 0..8 {
            out.extend(p.vertex(i, r(u64::from(i)), Some(false)));
        }
        for i in 100..108 {
            out.extend(p.pixel(i));
        }
        assert_eq!(
            out,
            [Triple {
                vs: 7,
                ps: 100,
                layout: None
            }]
        );
    }

    #[test]
    fn the_cap_holds() {
        let mut p = Pairing::new(3);
        let mut made = 0;
        for i in 0..10u32 {
            made += usize::from(p.vertex(i * 2, r(u64::from(i)), Some(false)).is_some());
            made += usize::from(p.pixel(i * 2 + 1).is_some());
        }
        assert_eq!((made, p.made()), (3, 3));
        let mut big = Pairing::new(usize::MAX);
        assert_eq!(big.cap, TRACKED, "never more than the maps remember");
        assert_eq!(big.pixel(1), None);
    }

    #[test]
    fn the_maps_stay_bounded() {
        let mut p = Pairing::new(MAX_GUESSES);
        for i in 0..(3 * TRACKED as u32) {
            p.vertex(i, r(u64::from(i)), None);
            p.pixel(i + 1_000_000);
            p.layout(i + 2_000_000, r(u64::from(i) + 1_000_000_000));
        }
        for len in [
            p.layouts.len(),
            p.by_ref.len(),
            p.early.len(),
            p.waiting.len(),
            p.no_inputs.len(),
        ] {
            assert!(len <= TRACKED, "{len}");
        }
        assert!(p.made() <= MAX_GUESSES);
    }
}
