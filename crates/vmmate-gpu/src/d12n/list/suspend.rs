//! Render passes suspended in one list and resumed in the next of one Execute12 group
//! (plan §5.4, §13.2 M5; S1 probe f).
//!
//! D3D12: a pass begun with `SUSPENDING` in list N is resumed by a pass begun with `RESUMING`
//! in list N + 1 of the same `ExecuteCommandLists`, on the same targets; a middle list may
//! resume and suspend one pass. Metal 4: the encoders open with
//! `MTL4RenderEncoderOptionSuspending` / `…Resuming`, no other encoder or command-buffer
//! operation comes between a suspended encoder and the one that resumes it, and every command
//! buffer of the chain goes in one `commit:count:`.
//!
//! [`links`] checks a group before encoding and gives each list its [`Link`]; a broken chain
//! sends all of its lists to the replay together, with one cause. During the encode,
//! [`Chain`] opens the pass's encoders with the right options and refuses anything that would
//! land between a suspended encoder and its resume, including a pass split inside a suspending
//! pass (a barrier, a clear of a bound target: [`Cause::SuspendWork`]) and a budget split of the
//! command buffer.
//!
//! Metal's commit validation requires every resuming encoder's descriptor to equal the
//! suspended one's (attachments, load and store actions, clear values, visibility buffer,
//! size; probe 2026-11-26). The first suspending encoder of a chain records its [`PassShape`],
//! which travels through the group with the lists ([`super::encode_linked`]'s `shape`) and
//! which each resume repeats: a Clear stays Clear (Metal clears once per chain, S1 probe f).
//! Chained encoders open with Store, set no deferred store action and carry no visibility
//! buffer.
//!
//! A chain is all or nothing: a list can fail mid-encode (a query, predication or suspend
//! fallback, a missing kernel, out of data pages) after the lists before it ended with a
//! suspended encoder, and a suspended pass committed without its resume is invalid. So
//! [`encode_chain`] encodes every list of a chain before any commit, commits them together only
//! when all encoded, and otherwise drops every job of the chain uncommitted; the executor then
//! replays all of the chain's lists in order.

use std::sync::Arc;

use vmmate_gpucmd::cmd12::Cmd12;

use super::super::d3d::pass_flags;
use super::super::enc::{Backend12, LoadAction, PassDesc};
use super::super::reg::{Obj12, Reg12, ViewTarget};
use super::query::Queries;
use super::{Cause, Cmds, ListFail, ListOut};

/// How a list's passes link to its neighbours in its Execute12 group ([`links`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Link {
    /// Its first pass resumes the previous list's suspended pass.
    pub resumes: bool,
    /// Its last pass is suspended and resumed by the next list.
    pub suspends: bool,
}

impl Link {
    pub(crate) const NONE: Link = Link {
        resumes: false,
        suspends: false,
    };
}

/// A pass's targets as subresources (resource, level, slice): colours by slot, then depth.
/// Views of one subresource compare equal (D3D12 compares resources, not descriptors).
type Targets = Vec<Option<(u32, u32, u32)>>;

/// A list's chain ends ([`ends`]): the targets of its resuming first pass and its suspending
/// last pass, whether any pass suspends, or why they break D3D12's rule.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Ends {
    resumes: Option<Targets>,
    suspends: Option<Targets>,
    /// A `BeginPass` has SUSPENDING: the list's group chains it to the next list.
    suspending: bool,
    broken: Option<Cause>,
}

impl Ends {
    /// A `BeginPass` has SUSPENDING (its group chains it to the next list).
    pub(crate) fn suspending(&self) -> bool {
        self.suspending
    }

    /// A list of an Execute12 group that is not encoded (stale, or refused before its encode):
    /// a chain through it is broken, so its neighbours replay too.
    pub(crate) fn lost() -> Ends {
        Ends {
            broken: Some(Cause::SuspendUnmatched),
            ..Ends::default()
        }
    }

    /// The link a list's own ends ask for, as if its neighbours matched (the dry run of a
    /// `ListClosed` check, which sees no group), or why its ends break D3D12's rule.
    pub(crate) fn own_link(&self) -> Result<Link, Cause> {
        match self.broken {
            Some(c) => Err(c),
            None => Ok(Link {
                resumes: self.resumes.is_some(),
                suspends: self.suspends.is_some(),
            }),
        }
    }
}

/// The chains of a group's lists by their [`ends`]: each list after one with a suspending pass
/// joins that list's chain; every other list starts one.
pub(crate) fn chains(ends: &[Ends]) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < ends.len() {
        let mut end = start + 1;
        while end < ends.len() && ends[end - 1].suspending {
            end += 1;
        }
        out.push(start..end);
        start = end;
    }
    out
}

/// Records that encode nothing (state only): the only ones allowed before a resuming pass and
/// after a suspending one.
pub(super) fn inert(c: &Cmd12<'_>) -> bool {
    matches!(
        c,
        Cmd12::SetPso { .. }
            | Cmd12::SetRootSig { .. }
            | Cmd12::RootConsts { .. }
            | Cmd12::RootView { .. }
            | Cmd12::RootTable { .. }
            | Cmd12::SetHeaps { .. }
            | Cmd12::Topology(_)
            | Cmd12::VertexBuffers { .. }
            | Cmd12::IndexBuffer { .. }
            | Cmd12::Viewports(_)
            | Cmd12::Scissors(_)
            | Cmd12::BlendFactor(_)
            | Cmd12::StencilRef(_)
            | Cmd12::DepthBounds { .. }
            | Cmd12::Targets { .. }
            | Cmd12::Predicate { buffer: 0, .. }
    )
}

/// A view's subresource; a view that is missing or not a texture keeps its id, so it compares
/// equal only to itself (its encode then fails on its own). The entry read joins `held`.
fn view_key<B: Backend12>(
    reg: &Reg12<B>,
    view: u32,
    held: &mut Vec<Arc<Obj12<B>>>,
) -> Option<(u32, u32, u32)> {
    if view == 0 {
        return None;
    }
    let o = reg.get(view);
    if let Some(o) = &o
        && !held.iter().any(|h| Arc::ptr_eq(h, o))
    {
        held.push(o.clone());
    }
    match o.as_deref() {
        Some(Obj12::View(v)) => match &v.target {
            ViewTarget::Texture { level, slice, .. } => Some((v.resource, *level, *slice)),
            _ => Some((u32::MAX, view, 0)),
        },
        _ => Some((u32::MAX, view, 0)),
    }
}

/// An API pass in progress during [`ends`]: its flags and the first `Targets` record after its
/// `BeginPass` (S2's form: the targets follow as their own record).
struct OpenPass {
    flags: u32,
    targets: Option<(Vec<u32>, u32)>,
}

impl OpenPass {
    fn targets<B: Backend12>(&self, reg: &Reg12<B>, held: &mut Vec<Arc<Obj12<B>>>) -> Targets {
        let (rtvs, dsv) = self.targets.clone().unwrap_or_default();
        let mut t: Targets = rtvs.iter().map(|&v| view_key(reg, v, held)).collect();
        t.push(view_key(reg, dsv, held));
        t
    }
}

/// A list's chain ends, read in one walk of its records (D3D12's rule: a resuming pass is the
/// list's first and nothing encodes before it; a suspending pass is its last, ended, and
/// nothing encodes after it). A record the reader rejects ends the walk; the list's encode then
/// fails on it.
pub(crate) fn ends<B: Backend12>(reg: &Reg12<B>, cmds: &mut (impl Cmds + ?Sized)) -> Ends {
    ends_held(reg, cmds, &mut Vec::new())
}

/// [`ends`], adding every entry it read to `held` (an encode ahead keeps them, S3b).
pub(crate) fn ends_held<B: Backend12>(
    reg: &Reg12<B>,
    cmds: &mut (impl Cmds + ?Sized),
    held: &mut Vec<Arc<Obj12<B>>>,
) -> Ends {
    let mut e = Ends::default();
    let mut begins = 0u32;
    let mut prefix_inert = true;
    let mut suspend_seen = false;
    let mut after_suspend = false;
    let mut pass: Option<OpenPass> = None;
    let walk = cmds.each(&mut |c| {
        if e.broken.is_some() {
            return Ok(());
        }
        if after_suspend && !inert(c) {
            e.broken = Some(Cause::SuspendWork);
            return Ok(());
        }
        match *c {
            Cmd12::BeginPass { flags } => {
                let resuming = flags & pass_flags::RESUMING != 0;
                if suspend_seen || (resuming && (begins != 0 || !prefix_inert)) {
                    e.broken = Some(Cause::SuspendWork);
                    return Ok(());
                }
                if flags & pass_flags::SUSPENDING != 0 {
                    suspend_seen = true;
                    e.suspending = true;
                }
                begins += 1;
                pass = Some(OpenPass {
                    flags,
                    targets: None,
                });
            }
            Cmd12::Targets { rtvs, dsv, .. } => {
                if let Some(p) = pass.as_mut().filter(|p| p.targets.is_none()) {
                    p.targets = Some((rtvs.iter().collect(), dsv));
                }
            }
            Cmd12::EndPass => {
                if let Some(p) = pass.take() {
                    if p.flags & pass_flags::RESUMING != 0 {
                        e.resumes = Some(p.targets(reg, held));
                    }
                    if p.flags & pass_flags::SUSPENDING != 0 {
                        e.suspends = Some(p.targets(reg, held));
                        after_suspend = true;
                    }
                }
            }
            _ => {}
        }
        prefix_inert &= inert(c);
        Ok(())
    });
    if walk.is_err() || e.broken.is_some() {
        return e;
    }
    if let Some(p) = pass {
        if p.flags & pass_flags::SUSPENDING != 0 {
            e.broken = Some(Cause::SuspendWork);
        } else if p.flags & pass_flags::RESUMING != 0 {
            e.resumes = Some(p.targets(reg, held));
        }
    }
    e
}

/// Each list's [`Link`] in an Execute12 group (lists in submission order), or why the chain it
/// belongs to goes to the replay: every list of a broken chain gets the same cause, and lists
/// outside any chain get [`Link::NONE`]. A list's chain ends are checked here; what happens
/// inside its passes is checked while it is encoded ([`super::encode_linked`]).
pub(crate) fn links<B: Backend12, C: Cmds + ?Sized>(
    reg: &Reg12<B>,
    lists: &mut [&mut C],
) -> Vec<Result<Link, Cause>> {
    let e: Vec<Ends> = lists.iter_mut().map(|c| ends(reg, &mut **c)).collect();
    link_ends(&e)
}

/// [`links`] from each list's [`ends`].
pub(crate) fn link_ends(ends: &[Ends]) -> Vec<Result<Link, Cause>> {
    let mut out = Vec::with_capacity(ends.len());
    for r in chains(ends) {
        let chain = &ends[r];
        let verdict = match chain.iter().find_map(|s| s.broken) {
            Some(c) => Err(c),
            None => ends_match(chain),
        };
        for s in chain {
            out.push(verdict.map(|()| Link {
                resumes: s.resumes.is_some(),
                suspends: s.suspends.is_some(),
            }));
        }
    }
    out
}

/// The executor's side of [`encode_chain`]: the jobs of one chain's lists.
pub(crate) trait ChainJobs<B: Backend12> {
    /// Encodes member `i` into its job: [`super::encode_linked`] with `link` and the chain's
    /// `shape` slot.
    fn encode(
        &mut self,
        i: usize,
        link: Link,
        shape: &mut Option<PassShape>,
    ) -> Result<ListOut<B>, ListFail>;
    /// Commits every member's job in one `commit:count:` (`Job12::commit_chain`).
    fn commit(&mut self, outs: &[ListOut<B>]) -> Result<(), String>;
    /// Drops member `i`'s job uncommitted (recycle it, or truncate it to the list's mark).
    fn discard(&mut self, i: usize);
}

/// Why a chain goes to the replay: the member that failed and why (`commit` failing is
/// [`ListFail::Metal`] on the last member).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChainFail {
    pub member: usize,
    pub fail: ListFail,
}

/// Encodes one chain of an Execute12 group (its members' [`links`] entries, in order; a list
/// outside any chain is a chain of one with [`Link::NONE`]) all or nothing: every member is
/// encoded first, then all are committed together. On `Err`, every member's job was discarded
/// and nothing was committed; the caller replays all of the chain's lists in order.
pub(crate) fn encode_chain<B: Backend12>(
    links: &[Link],
    jobs: &mut impl ChainJobs<B>,
) -> Result<Vec<ListOut<B>>, ChainFail> {
    let linked = links.first().is_some_and(|l| !l.resumes)
        && links.last().is_some_and(|l| !l.suspends)
        && links.windows(2).all(|w| w[0].suspends && w[1].resumes);
    let mut r = if linked {
        Ok(Vec::with_capacity(links.len()))
    } else {
        Err(ChainFail {
            member: 0,
            fail: ListFail::Malformed("not one chain"),
        })
    };
    let mut shape = None;
    for (i, &link) in links.iter().enumerate() {
        let Ok(outs) = &mut r else { break };
        match jobs.encode(i, link, &mut shape) {
            Ok(o) => outs.push(o),
            Err(fail) => r = Err(ChainFail { member: i, fail }),
        }
    }
    if let Ok(outs) = &r
        && jobs.commit(outs).is_err()
    {
        r = Err(ChainFail {
            member: links.len().saturating_sub(1),
            fail: ListFail::Metal("chain commit"),
        });
    }
    if r.is_err() {
        for i in 0..links.len() {
            jobs.discard(i);
        }
    }
    r
}

/// Whether a chain of well-formed lists pairs every suspend with a resume on the same targets.
fn ends_match(chain: &[Ends]) -> Result<(), Cause> {
    if chain[0].resumes.is_some() {
        return Err(Cause::ResumeUnmatched);
    }
    if chain[chain.len() - 1].suspends.is_some() {
        return Err(Cause::SuspendUnmatched);
    }
    for w in chain.windows(2) {
        match (&w[0].suspends, &w[1].resumes) {
            (Some(a), Some(b)) if a != b => return Err(Cause::SuspendTargets),
            (Some(_), None) => return Err(Cause::SuspendUnmatched),
            (None, Some(_)) => return Err(Cause::ResumeUnmatched),
            _ => {}
        }
    }
    Ok(())
}

/// The attachment actions and size of a chain's suspended pass, which every encoder that resumes
/// it repeats (colours by index, then depth and stencil).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PassShape {
    colors: Vec<(u32, LoadAction, [f64; 4])>,
    depth: Option<(LoadAction, f64)>,
    stencil: Option<(LoadAction, u32)>,
    size: (u32, u32),
}

impl PassShape {
    pub(super) fn of<B: Backend12>(desc: &PassDesc<'_, B>) -> Self {
        PassShape {
            colors: desc
                .colors
                .iter()
                .map(|c| (c.index, c.load, c.clear))
                .collect(),
            depth: desc.depth.as_ref().map(|d| (d.load, d.clear)),
            stencil: desc.stencil.as_ref().map(|s| (s.load, s.clear)),
            size: (desc.width, desc.height),
        }
    }

    /// Gives a resuming encoder's descriptor the suspended pass's actions and size; its
    /// attachments must be the same slots ([`links`] and [`Chain::options`] compared the
    /// subresources).
    pub(super) fn apply<B: Backend12>(&self, desc: &mut PassDesc<'_, B>) -> Result<(), ListFail> {
        let same = desc.colors.len() == self.colors.len()
            && desc
                .colors
                .iter()
                .zip(&self.colors)
                .all(|(c, s)| c.index == s.0)
            && desc.depth.is_some() == self.depth.is_some()
            && desc.stencil.is_some() == self.stencil.is_some();
        if !same {
            return Err(ListFail::Fallback(Cause::SuspendTargets));
        }
        for (c, s) in desc.colors.iter_mut().zip(&self.colors) {
            (c.load, c.clear) = (s.1, s.2);
        }
        if let (Some(d), Some(s)) = (desc.depth.as_mut(), self.depth) {
            (d.load, d.clear) = s;
        }
        if let (Some(d), Some(s)) = (desc.stencil.as_mut(), self.stencil) {
            (d.load, d.clear) = s;
        }
        (desc.width, desc.height) = self.size;
        Ok(())
    }
}

/// A list's chain state while it is encoded.
pub(super) struct Chain {
    link: Link,
    /// A suspended encoder waits for its resume (at the start of a resuming list too): only the
    /// render encoder that resumes it may be encoded next.
    pub(super) open: bool,
    /// The targets of the encoder this list suspended (None: the previous list's, which
    /// [`links`] compared).
    targets: Option<(Vec<u32>, u32)>,
    /// The API pass in progress suspends: its encoders open with SUSPENDING.
    suspending: bool,
    /// The chain's suspended pass, which every resume repeats (in from the previous list).
    pub(super) shape: Option<PassShape>,
}

impl Chain {
    pub(super) fn new(link: Link) -> Self {
        Chain {
            link,
            open: link.resumes,
            targets: None,
            suspending: false,
            shape: None,
        }
    }

    /// A `BeginPass` with `flags`: a suspending or resuming pass in a list encoded on its own
    /// goes to the replay ([`Cause::SuspendResume`]).
    pub(super) fn begin_pass(&mut self, flags: u32) -> Result<(), ListFail> {
        if self.link == Link::NONE && flags & (pass_flags::SUSPENDING | pass_flags::RESUMING) != 0 {
            return Err(ListFail::Fallback(Cause::SuspendResume));
        }
        self.suspending = self.link.suspends && flags & pass_flags::SUSPENDING != 0;
        Ok(())
    }

    pub(super) fn end_pass(&mut self) {
        self.suspending = false;
    }

    /// A suspending or resuming API pass that opened no encoder still needs one at its end:
    /// the chain must have an encoder to suspend, or one that resumes and stores.
    pub(super) fn needs_encoder(&self) -> bool {
        self.suspending || self.open
    }

    /// The options of a render encoder opened now on (`rtvs`, `dsv`): (suspending, resuming).
    /// A chained encoder carries no visibility buffer, so no occlusion query may count in it.
    pub(super) fn options(
        &mut self,
        rtvs: &[u32],
        dsv: u32,
        q: &Queries,
    ) -> Result<(bool, bool), ListFail> {
        let resuming = self.open;
        if resuming
            && let Some((r, d)) = &self.targets
            && (r.as_slice() != rtvs || *d != dsv)
        {
            return Err(ListFail::Fallback(Cause::SuspendTargets));
        }
        if (self.suspending || resuming) && q.counting() {
            return Err(ListFail::Fallback(Cause::SuspendQuery));
        }
        self.open = false;
        Ok((self.suspending, resuming))
    }

    /// A SUSPENDING encoder on (`rtvs`, `dsv`) ended.
    pub(super) fn suspended(&mut self, rtvs: Vec<u32>, dsv: u32) {
        self.open = true;
        self.targets = Some((rtvs, dsv));
    }

    /// Anything but the resuming render encoder may be encoded now.
    pub(super) fn free(&self) -> Result<(), ListFail> {
        if self.open {
            Err(ListFail::Fallback(Cause::SuspendWork))
        } else {
            Ok(())
        }
    }

    /// At the list end: suspended exactly when the link says so.
    pub(super) fn finish(&self) -> Result<(), ListFail> {
        if self.open == self.link.suspends {
            Ok(())
        } else {
            Err(ListFail::Fallback(Cause::SuspendWork))
        }
    }
}
