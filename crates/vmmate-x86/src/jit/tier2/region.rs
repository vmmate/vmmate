//! The region a profile saw: its nodes (guest instructions by inline context) laid out in
//! reverse postorder from the head, the hotter successor of each branch next, and what the
//! lowering needs to know about each: how many compiled edges reach it, and whether a back edge
//! does (its code then starts with a safe-point check, one per loop iteration).

use super::Profile;
use crate::decode::{Inst, Op};

/// Not compiled (stopped, or not reached from the head without a stopped node).
pub(super) const NONE: u32 = u32::MAX;

pub(super) struct Region<'p> {
    pub p: &'p Profile,
    /// Compiled nodes in layout order; node 0 (the head) first.
    pub order: Vec<u32>,
    /// Each node's index in order, or NONE.
    pub pos: Vec<u32>,
    /// Edges from compiled nodes into each node (the head counts its entry too).
    pub preds: Vec<u32>,
    /// A back edge (in layout order) reaches the node.
    pub header: Vec<bool>,
    /// The loops' bodies: the natural loops of the back edges, those of one header merged unless
    /// one body lies strictly inside the other. A switch's cases and a loop's `continue` are
    /// one loop; when the head is an inner loop's header, an outer loop comes back to it too,
    /// and the inner loop's exit into the outer one is still an exit. A guest branch back to an
    /// address at or before its own that the layout made a forward edge (a head inside the
    /// loop: its `jmp top`, the loop rotated) has its own natural loop too, never merged: from
    /// that head, the rotated loop's back edge reaches the outer loop through its header, and
    /// its body took the outer loop in, so the inner loop's exit had no check.
    pub loops: Vec<Vec<bool>>,
}

impl<'p> Region<'p> {
    pub fn new(p: &'p Profile, stop: &[bool]) -> Self {
        let n = p.nodes.len();
        let mut seen = vec![false; n];
        let mut post = Vec::with_capacity(n);
        // iterative DFS; successors visited coldest first, so the hottest ends up right after
        // its predecessor in reverse postorder
        let kids = |u: u32| {
            let mut v: Vec<(u32, u32)> = p.nodes[u as usize]
                .succ
                .iter()
                .copied()
                .filter(|&(s, _)| !stop[s as usize] && p.nodes[s as usize].ok)
                .collect();
            v.sort_by_key(|&(s, c)| (c, std::cmp::Reverse(s)));
            v
        };
        let mut stack = vec![(0u32, kids(0), 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            if top.2 < top.1.len() {
                let s = top.1[top.2].0;
                top.2 += 1;
                if !seen[s as usize] {
                    seen[s as usize] = true;
                    let k = kids(s);
                    stack.push((s, k, 0));
                }
            } else {
                post.push(top.0);
                stack.pop();
            }
        }
        let order: Vec<u32> = post.into_iter().rev().collect();
        let mut pos = vec![NONE; n];
        for (k, &u) in order.iter().enumerate() {
            pos[u as usize] = k as u32;
        }
        let mut preds = vec![0u32; n];
        let mut from: Vec<Vec<u32>> = vec![Vec::new(); n];
        let mut header = vec![false; n];
        let mut back = Vec::new();
        preds[0] = 1;
        for &u in &order {
            for &(s, _) in &p.nodes[u as usize].succ {
                if pos[s as usize] != NONE {
                    preds[s as usize] += 1;
                    from[s as usize].push(u);
                    if pos[s as usize] <= pos[u as usize] {
                        header[s as usize] = true;
                        back.push((u, s));
                    }
                }
            }
        }
        // a back edge u -> h: h and every node that reaches u without passing h; a node laid
        // out before h is outside (it is in an irreducible part, so its edges count as exits)
        let mut loops: Vec<(u32, Vec<bool>)> = Vec::with_capacity(back.len());
        for (u, h) in back {
            let mut body = vec![false; n];
            body[h as usize] = true;
            let mut work = vec![u];
            while let Some(x) = work.pop() {
                if body[x as usize] || pos[x as usize] < pos[h as usize] {
                    continue;
                }
                body[x as usize] = true;
                work.extend_from_slice(&from[x as usize]);
            }
            loops.push((h, body));
        }
        let inside = |a: &[bool], b: &[bool]| a.iter().zip(b).all(|(&x, &y)| !x || y);
        let mut k = 0;
        while k < loops.len() {
            let j = (k + 1..loops.len()).find(|&j| {
                loops[j].0 == loops[k].0
                    && inside(&loops[j].1, &loops[k].1) == inside(&loops[k].1, &loops[j].1)
            });
            match j {
                Some(j) => {
                    let (_, b) = loops.swap_remove(j);
                    for (x, y) in loops[k].1.iter_mut().zip(b) {
                        *x |= y;
                    }
                }
                None => k += 1,
            }
        }
        let mut loops: Vec<Vec<bool>> = loops.into_iter().map(|l| l.1).collect();
        for &u in &order {
            let node = &p.nodes[u as usize];
            if !node
                .inst
                .as_ref()
                .is_some_and(|i| matches!(i.op, Op::Jcc | Op::Jmp))
            {
                continue;
            }
            for &(h, _) in &node.succ {
                let t = &p.nodes[h as usize];
                if pos[h as usize] == NONE
                    || pos[h as usize] <= pos[u as usize]
                    || t.ctx != node.ctx
                    || t.rip > node.rip
                {
                    continue;
                }
                let mut body = vec![false; n];
                body[h as usize] = true;
                let mut work = vec![u];
                while let Some(x) = work.pop() {
                    if !body[x as usize] {
                        body[x as usize] = true;
                        work.extend_from_slice(&from[x as usize]);
                    }
                }
                loops.push(body);
            }
        }
        Region {
            p,
            order,
            pos,
            preds,
            header,
            loops,
        }
    }

    /// The edge from node u to the compiled node s (None: anything outside the region) leaves
    /// a loop u is in.
    pub fn leaves(&self, u: u32, s: Option<u32>) -> bool {
        self.loops
            .iter()
            .any(|b| b[u as usize] && s.is_none_or(|s| !b[s as usize]))
    }

    /// The node's state is the canonical one (several edges, or a back edge, reach it).
    pub fn join(&self, n: u32) -> bool {
        n == 0 || self.preds[n as usize] != 1 || self.header[n as usize]
    }

    pub fn inst(&self, n: u32) -> &Inst {
        self.p.nodes[n as usize]
            .inst
            .as_ref()
            .expect("a compiled node was executed")
    }

    pub fn rip(&self, n: u32) -> u64 {
        self.p.nodes[n as usize].rip
    }

    pub fn ctx(&self, n: u32) -> u32 {
        self.p.nodes[n as usize].ctx
    }

    /// The compiled node at (ctx, rip).
    pub fn find(&self, ctx: u32, rip: u64) -> Option<u32> {
        self.p
            .ids
            .get(&(ctx, rip))
            .copied()
            .filter(|&n| self.pos[n as usize] != NONE)
    }

    /// The node's successors the profile saw, hottest first: (node, compiled, count).
    pub fn succ(&self, n: u32) -> Vec<(u32, bool, u32)> {
        let mut v: Vec<(u32, bool, u32)> = self.p.nodes[n as usize]
            .succ
            .iter()
            .map(|&(s, c)| (s, self.pos[s as usize] != NONE, c))
            .collect();
        v.sort_by_key(|&(s, _, c)| (std::cmp::Reverse(c), s));
        v
    }
}
