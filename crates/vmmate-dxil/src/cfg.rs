//! Control-flow structurization: an LLVM CFG (reducible, as DXIL requires) becomes a tree of
//! structured statements (if / loop / labeled block + jumps), which `msl` prints as goto-free
//! MSL (Metal has no `goto`).
//!
//! The algorithm is the dominator-tree translation of N. Ramsey, "Beyond Relooper: recursive
//! translation of unstructured control flow to structured control flow" (ICFP 2022), with
//! one change for GPUs: a node that a loop exits to is always placed after that loop, never
//! inside it. The paper's translation is correct for sequential code but would put the code
//! after a single-exit loop inside the loop body, so threads of a quad that leave the loop
//! early would run it while their neighbours still loop: implicit derivatives (`Sample`) and
//! wave operations there would see diverged lanes. Here every loop exit target is a "merge"
//! node of the loop header, so all lanes reconverge after the loop, as in the source HLSL.
//!
//! - Nodes are basic blocks reachable from the entry; unreachable blocks are dropped.
//! - A forward edge goes to a higher reverse-postorder number; a back edge goes to a loop
//!   header that dominates its source (otherwise the CFG is irreducible: an error).
//! - A merge node has two or more forward in-edges, or is a loop exit target. It is emitted
//!   after a labeled block wrapping the code of its placement parent; a branch to it is a jump
//!   out of that block. Other nodes are emitted inline at their single forward in-edge.

use std::collections::HashMap;

use crate::Error;

/// A jump target: the end of a labeled block (its follower runs next), or a loop's head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Label {
    /// The block followed by the merge node `n`.
    Block(u32),
    /// The loop headed by `n` (continue).
    Loop(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stmt {
    /// The non-terminator instructions of basic block `n`.
    Code(u32),
    /// Phi copies for the CFG edge (from, to).
    Copies(u32, u32),
    /// `if (cond of block n's terminator) { then } else { els }`.
    If {
        block: u32,
        then: Vec<Stmt>,
        els: Vec<Stmt>,
    },
    /// Block n's switch as one flat chain: `if (x == a || x == b) { arm } else if ... else
    /// { default }`. The arms are siblings (one nesting level, however many there are), so
    /// a 65k-way switch costs neither structurizer nor emitter recursion depth.
    Switch {
        block: u32,
        /// (case values, code) per distinct non-default target, in first-appearance order.
        arms: Vec<(Vec<i64>, Vec<Stmt>)>,
        default: Vec<Stmt>,
    },
    /// `while (true) { body }` (the body never falls through).
    Loop {
        header: u32,
        body: Vec<Stmt>,
    },
    /// A labeled block: `body`, then the code of merge node `follower`.
    Block {
        follower: u32,
        body: Vec<Stmt>,
    },
    Jump(Label),
    /// The return of block n.
    Return(u32),
    Unreachable,
}

/// The CFG of one function.
pub struct Cfg {
    pub succ: Vec<Vec<u32>>,
    pub pred: Vec<Vec<u32>>,
    /// Reverse-postorder number per block (u32::MAX = unreachable).
    pub rpo: Vec<u32>,
    pub order: Vec<u32>,
    pub idom: Vec<u32>,
    /// Natural loops: header and member blocks (a bitset).
    pub loops: Vec<(u32, BitSet)>,
    /// The loop index of a header block (NONE for other blocks).
    loop_of: Vec<u32>,
}

/// A fixed-size bitset over block numbers.
#[derive(Debug, Clone)]
pub struct BitSet(Vec<u64>);

impl BitSet {
    fn new(n: usize) -> Self {
        BitSet(vec![0; n.div_ceil(64)])
    }

    pub fn get(&self, i: usize) -> bool {
        self.0.get(i / 64).is_some_and(|w| w >> (i % 64) & 1 != 0)
    }

    fn set(&mut self, i: usize) {
        if let Some(w) = self.0.get_mut(i / 64) {
            *w |= 1 << (i % 64);
        }
    }
}

/// The terminator shape of a block, as the structurizer needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Term {
    Br(u32),
    CondBr(u32, u32),
    /// default, cases (value, target)
    Switch(u32, Vec<(i64, u32)>),
    Return,
    Unreachable,
}

const NONE: u32 = u32::MAX;
const MAX_BLOCKS: usize = 1 << 16;
/// Nesting cap of the structured tree (do_tree, block wrappers and the emitter recurse once per
/// level; real shaders nest a few dozen levels). With the translator's 64 MiB worker stack this
/// leaves a wide margin.
const MAX_NEST: u32 = 1024;
/// Work cap: loops x blocks (loop bitsets, the placement scan) and dominator-iteration steps.
/// Real shaders stay far below it (2,000 blocks x 50 loops = 100,000).
const MAX_WORK: usize = 1 << 24;
/// Switch cases per function (each costs a few hundred bytes of tree and output; real
/// shaders have hundreds). A 65k-way switch fits four times over.
const MAX_CASES: usize = 1 << 18;

fn err(m: impl Into<String>) -> Error {
    Error::Unsupported(m.into())
}

impl Cfg {
    pub fn new(terms: &[Term]) -> Result<Self, Error> {
        let n = terms.len();
        if n == 0 || n > MAX_BLOCKS {
            return Err(err("block count"));
        }
        let mut succ: Vec<Vec<u32>> = terms
            .iter()
            .map(|t| match t {
                Term::Br(a) => vec![*a],
                Term::CondBr(a, b) => vec![*a, *b],
                Term::Switch(d, cs) => {
                    let mut v = vec![*d];
                    v.extend(cs.iter().map(|c| c.1));
                    v
                }
                Term::Return | Term::Unreachable => Vec::new(),
            })
            .collect();
        for s in &mut succ {
            let mut seen = std::collections::HashSet::new();
            s.retain(|x| seen.insert(*x));
            if s.iter().any(|&x| x as usize >= n) {
                return Err(Error::Malformed("branch target out of range".into()));
            }
        }
        // From here every block number (successors, predecessors, idoms, rpo entries) is
        // < n: the tables are indexed through `at` / `set`, which cannot panic.
        // iterative DFS postorder from block 0
        let mut post = Vec::with_capacity(n);
        let mut visited = vec![false; n];
        let mut stack: Vec<(u32, usize)> = vec![(0, 0)];
        set(&mut visited, 0, true);
        while let Some(top) = stack.last_mut() {
            let (b, i) = *top;
            match succ.get(b as usize).and_then(|s| s.get(i)) {
                Some(&s) => {
                    top.1 = i.saturating_add(1);
                    if !at(&visited, s, true) {
                        set(&mut visited, s, true);
                        stack.push((s, 0));
                    }
                }
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        let order: Vec<u32> = post.iter().rev().copied().collect();
        let mut rpo = vec![NONE; n];
        for (i, &b) in order.iter().enumerate() {
            set(&mut rpo, b, i as u32);
        }
        let mut pred = vec![Vec::new(); n];
        for (b, ss) in succ.iter().enumerate() {
            if at(&rpo, b as u32, NONE) == NONE {
                continue;
            }
            for &s in ss {
                if let Some(p) = pred.get_mut(s as usize) {
                    p.push(b as u32);
                }
            }
        }
        // dominators (Cooper, Harvey, Kennedy)
        let mut idom = vec![NONE; n];
        set(&mut idom, 0, 0);
        let mut changed = true;
        let mut steps = 0usize;
        while changed {
            changed = false;
            for &b in order.iter().skip(1) {
                let mut new = NONE;
                for &p in pred.get(b as usize).map_or(&[][..], |v| v) {
                    if at(&idom, p, NONE) == NONE {
                        continue;
                    }
                    new = if new == NONE {
                        p
                    } else {
                        intersect(&idom, &rpo, p, new, &mut steps)?
                    };
                }
                steps = steps.saturating_add(1);
                if steps > MAX_WORK.saturating_mul(4) {
                    return Err(err("control flow too large (dominators)"));
                }
                if new != NONE && at(&idom, b, NONE) != new {
                    set(&mut idom, b, new);
                    changed = true;
                }
            }
        }
        let mut cfg = Cfg {
            succ,
            pred,
            rpo,
            order,
            idom,
            loops: Vec::new(),
            loop_of: vec![NONE; n],
        };
        // back edges must go to dominating headers (reducibility); collect natural loops
        for &b in &cfg.order.clone() {
            for &s in &cfg.succ.get(b as usize).cloned().unwrap_or_default() {
                if at(&cfg.rpo, s, NONE) <= at(&cfg.rpo, b, NONE) {
                    if !cfg.dominates(s, b) {
                        return Err(err("irreducible control flow"));
                    }
                    cfg.add_loop_edge(s, b)?;
                }
            }
        }
        Ok(cfg)
    }

    pub fn dominates(&self, a: u32, mut b: u32) -> bool {
        // the idom chain is at most n long (each step moves to a lower rpo number)
        for _ in 0..=self.idom.len() {
            if a == b {
                return true;
            }
            let d = at(&self.idom, b, NONE);
            if d == b || d == NONE {
                return false;
            }
            b = d;
        }
        false
    }

    fn add_loop_edge(&mut self, header: u32, latch: u32) -> Result<(), Error> {
        let n = self.succ.len();
        let idx = match at(&self.loop_of, header, NONE) {
            NONE => {
                if self.loops.len().saturating_add(1).saturating_mul(n) > MAX_WORK {
                    return Err(err("control flow too large (loops x blocks)"));
                }
                let mut bits = BitSet::new(n);
                bits.set(header as usize);
                let i = self.loops.len();
                self.loops.push((header, bits));
                set(&mut self.loop_of, header, i as u32);
                i
            }
            i => i as usize,
        };
        let pred = &self.pred;
        let bits = &mut self.loops.get_mut(idx).ok_or_else(|| err("loop index"))?.1;
        let mut work = vec![latch];
        while let Some(x) = work.pop() {
            if bits.get(x as usize) {
                continue;
            }
            bits.set(x as usize);
            if let Some(ps) = pred.get(x as usize) {
                work.extend(ps.iter().copied());
            }
        }
        Ok(())
    }

    pub fn reachable(&self, b: u32) -> bool {
        self.rpo.get(b as usize).is_some_and(|&r| r != NONE)
    }

    fn is_header(&self, b: u32) -> bool {
        self.loop_of.get(b as usize).is_some_and(|&l| l != NONE)
    }

    fn in_loop(&self, header: u32, b: u32) -> bool {
        match self.loop_of.get(header as usize) {
            Some(&l) if l != NONE => self
                .loops
                .get(l as usize)
                .is_some_and(|x| x.1.get(b as usize)),
            _ => false,
        }
    }

    /// Reverse-postorder number of `b` (NONE when unreachable or out of range).
    fn rpo_of(&self, b: u32) -> u32 {
        at(&self.rpo, b, NONE)
    }
}

/// `v[i]`, or `default` past the end (block numbers are checked against the tables first).
fn at<T: Copy>(v: &[T], i: u32, default: T) -> T {
    v.get(i as usize).copied().unwrap_or(default)
}

/// `v[i] = x` when `i` is in range.
fn set<T>(v: &mut [T], i: u32, x: T) {
    if let Some(e) = v.get_mut(i as usize) {
        *e = x;
    }
}

fn intersect(
    idom: &[u32],
    rpo: &[u32],
    mut a: u32,
    mut b: u32,
    steps: &mut usize,
) -> Result<u32, Error> {
    let too_large = || err("control flow too large (dominators)");
    while a != b {
        while at(rpo, a, NONE) > at(rpo, b, NONE) {
            a = at(idom, a, NONE);
            *steps = steps.saturating_add(1);
            if *steps > MAX_WORK.saturating_mul(4) || a == NONE {
                return Err(too_large());
            }
        }
        while at(rpo, b, NONE) > at(rpo, a, NONE) {
            b = at(idom, b, NONE);
            *steps = steps.saturating_add(1);
            if *steps > MAX_WORK.saturating_mul(4) || b == NONE {
                return Err(too_large());
            }
        }
    }
    Ok(a)
}

/// The code a labeled-block wrapper encloses.
type Inner<'f, B> = dyn FnMut(&mut B, &mut Vec<Ctx>) -> Result<Vec<Stmt>, Error> + 'f;

/// The structured translation.
struct Builder<'a> {
    cfg: &'a Cfg,
    terms: &'a [Term],
    /// Placement children per node (merge nodes only), and whether a node is a merge node.
    children: Vec<Vec<u32>>,
    merge: Vec<bool>,
    emitted: Vec<bool>,
    depth: u32,
    /// Switch cases seen so far, against MAX_CASES.
    work: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Loop(u32),
    Block(u32),
}

/// Structurize a function given its terminators (block 0 is the entry).
pub fn structurize(terms: &[Term]) -> Result<(Cfg, Vec<Stmt>), Error> {
    let cfg = Cfg::new(terms)?;
    let n = terms.len();
    let mut merge = vec![false; n];
    let mut children = vec![Vec::new(); n];
    // depth of a loop = number of loops containing its header (loops <= MAX_WORK / blocks,
    // so this and the scan below stay within MAX_WORK)
    let ldepth: Vec<usize> = cfg
        .loops
        .iter()
        .map(|(h, _)| cfg.loops.iter().filter(|(_, s)| s.get(*h as usize)).count())
        .collect();
    for &b in &cfg.order {
        let fwd_in = cfg.pred.get(b as usize).map_or(0, |ps| {
            ps.iter()
                .filter(|&&p| cfg.rpo_of(p) < cfg.rpo_of(b))
                .count()
        });
        if b == 0 {
            continue;
        }
        let d = at(&cfg.idom, b, NONE);
        // the outermost loop containing the idom but not b
        let mut parent = d;
        let mut best_depth = usize::MAX;
        for ((h, bits), &depth) in cfg.loops.iter().zip(&ldepth) {
            if bits.get(d as usize) && !bits.get(b as usize) && depth < best_depth {
                best_depth = depth;
                parent = *h;
            }
        }
        let exit_target = parent != d || (cfg.is_header(d) && !cfg.in_loop(d, b));
        if fwd_in >= 2 || exit_target {
            set(&mut merge, b, true);
            children
                .get_mut(parent as usize)
                .ok_or_else(|| Error::Malformed(format!("block {b} has no dominator")))?
                .push(b);
        }
    }
    for c in &mut children {
        // highest reverse-postorder number first (outermost block)
        c.sort_by_key(|&x| std::cmp::Reverse(cfg.rpo_of(x)));
    }
    let mut bld = Builder {
        cfg: &cfg,
        terms,
        children,
        merge,
        emitted: vec![false; n],
        depth: 0,
        work: 0,
    };
    let mut ctx = Vec::new();
    let tree = bld.do_tree(0, &mut ctx)?;
    for &b in &cfg.order {
        if !at(&bld.emitted, b, false) {
            return Err(Error::Malformed(format!("block {b} was not placed")));
        }
    }
    Ok((cfg, tree))
}

impl Builder<'_> {
    /// Count `n` switch cases against MAX_CASES.
    fn charge(&mut self, n: usize) -> Result<(), Error> {
        self.work = self.work.saturating_add(n);
        if self.work > MAX_CASES {
            return Err(err("control flow too large (switch cases)"));
        }
        Ok(())
    }

    fn do_tree(&mut self, x: u32, ctx: &mut Vec<Ctx>) -> Result<Vec<Stmt>, Error> {
        if at(&self.emitted, x, true) {
            return Err(Error::Malformed(format!("block {x} placed twice")));
        }
        set(&mut self.emitted, x, true);
        self.depth = self.depth.saturating_add(1);
        if self.depth > MAX_NEST {
            return Err(err("control flow nested too deeply"));
        }
        let kids = self.children.get(x as usize).cloned().unwrap_or_default();
        let out = if self.cfg.is_header(x) {
            let (outside, inside): (Vec<u32>, Vec<u32>) =
                kids.into_iter().partition(|&y| !self.cfg.in_loop(x, y));
            self.wrap(&outside, ctx, &mut |b, ctx| {
                ctx.push(Ctx::Loop(x));
                let body = b.wrap(&inside, ctx, &mut |b, ctx| b.node(x, ctx));
                ctx.pop();
                Ok(vec![Stmt::Loop {
                    header: x,
                    body: body?,
                }])
            })?
        } else {
            self.wrap(&kids, ctx, &mut |b, ctx| b.node(x, ctx))?
        };
        self.depth = self.depth.saturating_sub(1);
        Ok(out)
    }

    fn wrap(
        &mut self,
        ys: &[u32],
        ctx: &mut Vec<Ctx>,
        inner: &mut Inner<'_, Self>,
    ) -> Result<Vec<Stmt>, Error> {
        let Some((&y, rest)) = ys.split_first() else {
            return inner(self, ctx);
        };
        // each wrapper is a level of the tree (and of this recursion)
        self.depth = self.depth.saturating_add(1);
        if self.depth > MAX_NEST {
            return Err(err("control flow nested too deeply"));
        }
        ctx.push(Ctx::Block(y));
        let body = self.wrap(rest, ctx, inner);
        ctx.pop();
        self.depth = self.depth.saturating_sub(1);
        let mut out = vec![Stmt::Block {
            follower: y,
            body: body?,
        }];
        out.extend(self.do_tree(y, ctx)?);
        Ok(out)
    }

    fn node(&mut self, x: u32, ctx: &mut Vec<Ctx>) -> Result<Vec<Stmt>, Error> {
        let mut out = vec![Stmt::Code(x)];
        let term = self
            .terms
            .get(x as usize)
            .ok_or_else(|| Error::Malformed(format!("block {x}")))?;
        match term {
            Term::Br(t) => out.extend(self.branch(x, *t, ctx)?),
            Term::CondBr(t, f) => {
                if t == f {
                    out.extend(self.branch(x, *t, ctx)?);
                } else {
                    let then = self.branch(x, *t, ctx)?;
                    let els = self.branch(x, *f, ctx)?;
                    out.push(Stmt::If {
                        block: x,
                        then,
                        els,
                    });
                }
            }
            Term::Switch(default, cases) => {
                // group case values by target, in first-appearance order (hashed: a switch
                // may have 65k cases and as many targets)
                self.charge(cases.len())?;
                let mut groups: Vec<(u32, Vec<i64>)> = Vec::new();
                let mut group_of: HashMap<u32, usize> = HashMap::new();
                for &(v, t) in cases {
                    if t == *default {
                        continue;
                    }
                    match group_of.get(&t).and_then(|&g| groups.get_mut(g)) {
                        Some(g) => g.1.push(v),
                        None => {
                            group_of.insert(t, groups.len());
                            groups.push((t, vec![v]));
                        }
                    }
                }
                // branch code is generated in forward order so inlined nodes keep their
                // natural order; the default arm comes first, as before
                let default = self.branch(x, *default, ctx)?;
                let mut arms = Vec::with_capacity(groups.len());
                for (t, vals) in groups {
                    arms.push((vals, self.branch(x, t, ctx)?));
                }
                if arms.is_empty() {
                    out.extend(default);
                } else {
                    out.push(Stmt::Switch {
                        block: x,
                        arms,
                        default,
                    });
                }
            }
            Term::Return => out.push(Stmt::Return(x)),
            Term::Unreachable => out.push(Stmt::Unreachable),
        }
        Ok(out)
    }

    fn branch(&mut self, x: u32, t: u32, ctx: &mut Vec<Ctx>) -> Result<Vec<Stmt>, Error> {
        let cfg = self.cfg;
        let mut out = vec![Stmt::Copies(x, t)];
        if cfg.rpo_of(t) <= cfg.rpo_of(x) {
            if !ctx.contains(&Ctx::Loop(t)) {
                return Err(Error::Malformed(format!(
                    "back edge {x}->{t} outside its loop"
                )));
            }
            out.push(Stmt::Jump(Label::Loop(t)));
        } else if at(&self.merge, t, false) {
            if !ctx.contains(&Ctx::Block(t)) {
                return Err(Error::Malformed(format!("jump {x}->{t} outside its block")));
            }
            out.push(Stmt::Jump(Label::Block(t)));
        } else {
            out.extend(self.do_tree(t, ctx)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count_loops(s: &[Stmt]) -> usize {
        s.iter()
            .map(|x| match x {
                Stmt::Loop { body, .. } => 1 + count_loops(body),
                Stmt::Block { body, .. } => count_loops(body),
                Stmt::If { then, els, .. } => count_loops(then) + count_loops(els),
                Stmt::Switch { arms, default, .. } => {
                    arms.iter().map(|a| count_loops(&a.1)).sum::<usize>() + count_loops(default)
                }
                _ => 0,
            })
            .sum()
    }

    #[test]
    fn diamond() {
        // 0 -> 1 | 2 -> 3 -> ret
        let t = [Term::CondBr(1, 2), Term::Br(3), Term::Br(3), Term::Return];
        let (_, s) = structurize(&t).unwrap();
        assert!(matches!(s[0], Stmt::Block { follower: 3, .. }));
    }

    #[test]
    fn single_exit_loop_exit_is_after_the_loop() {
        // 0 -> 1(header) -> 2 (body) -> 1 ; 1 -> 3 (exit) -> ret
        let t = [Term::Br(1), Term::CondBr(2, 3), Term::Br(1), Term::Return];
        let (_, s) = structurize(&t).unwrap();
        assert_eq!(count_loops(&s), 1);
        // block 3's code must not be inside the loop
        fn find_code_in_loop(s: &[Stmt], inside: bool, b: u32) -> bool {
            s.iter().any(|x| match x {
                Stmt::Code(c) => *c == b && inside,
                Stmt::Loop { body, .. } => find_code_in_loop(body, true, b),
                Stmt::Block { body, .. } => find_code_in_loop(body, inside, b),
                Stmt::If { then, els, .. } => {
                    find_code_in_loop(then, inside, b) || find_code_in_loop(els, inside, b)
                }
                _ => false,
            })
        }
        assert!(!find_code_in_loop(&s, false, 3));
    }

    #[test]
    fn irreducible_is_rejected() {
        // 0 -> 1 | 2 ; 1 -> 2 ; 2 -> 1
        let t = [
            Term::CondBr(1, 2),
            Term::Br(2),
            Term::CondBr(1, 3),
            Term::Return,
        ];
        assert!(structurize(&t).is_err());
    }

    #[test]
    fn nested_loops_with_break() {
        // 0 -> 1 (outer hdr) ; 1 -> 2 | 6 ; 2 (inner hdr) -> 3 | 5 ; 3 -> 4 | 5 (break) ;
        // 4 -> 2 ; 5 -> 1 ; 6 ret
        let t = [
            Term::Br(1),
            Term::CondBr(2, 6),
            Term::CondBr(3, 5),
            Term::CondBr(4, 5),
            Term::Br(2),
            Term::Br(1),
            Term::Return,
        ];
        let (_, s) = structurize(&t).unwrap();
        assert_eq!(count_loops(&s), 2);
    }

    /// A switch is one flat statement however many targets it has (it used to nest an if
    /// per target, uncounted by the nesting cap).
    #[test]
    fn wide_switch_is_flat() {
        let n = 65000u32;
        let mut t = vec![Term::Switch(
            n + 1,
            (0..n).map(|i| (i64::from(i), i + 1)).collect(),
        )];
        t.extend((0..n).map(|_| Term::Br(n + 1)));
        t.push(Term::Return);
        let (_, s) = structurize(&t).unwrap();
        fn depth(s: &[Stmt]) -> usize {
            s.iter()
                .map(|x| match x {
                    Stmt::If { then, els, .. } => 1 + depth(then).max(depth(els)),
                    Stmt::Switch { arms, default, .. } => {
                        1 + arms
                            .iter()
                            .map(|a| depth(&a.1))
                            .max()
                            .unwrap_or(0)
                            .max(depth(default))
                    }
                    Stmt::Loop { body, .. } | Stmt::Block { body, .. } => 1 + depth(body),
                    _ => 0,
                })
                .max()
                .unwrap_or(0)
        }
        assert!(depth(&s) <= 3, "depth {}", depth(&s));
    }

    #[test]
    fn switch_and_unreachable_blocks() {
        let t = [
            Term::Switch(3, vec![(1, 1), (2, 2), (5, 1)]),
            Term::Br(3),
            Term::Br(3),
            Term::Return,
            Term::Br(0), // unreachable
        ];
        let (cfg, _) = structurize(&t).unwrap();
        assert!(!cfg.reachable(4));
    }
}
