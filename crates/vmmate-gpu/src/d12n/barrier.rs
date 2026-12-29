//! The D3D12 barrier policy on Metal 4 (plan §5.6, §13.1 H1, §13.2 M4).
//!
//! Metal 4 tracks no hazards, so every ordering D3D12 gives an app must be explicit:
//! - **Every encoder open** gets a full queue barrier (All → All). D3D12 orders work no app barrier
//!   names: target writes across the passes we form, copies to the same destination, query writes
//!   before a resolve (H1). Both modes keep it: an app barrier for a resource an earlier encoder
//!   wrote can arrive after the next encoder opened, and an encoder barrier orders only its own
//!   encoder, so the open barrier cannot know its consumer stages.
//! - **Inside a render pass**, a barrier whose producer stages include Fragment and whose consumer
//!   stages include a pre-raster stage cannot be ordered on a TBDR GPU (M4), and a barrier on a
//!   bound attachment changes how the pass must store it: both end the pass, and the next encoder's
//!   queue barrier orders the work. Other barriers become one encoder barrier before the next draw.
//! - **Inside a compute encoder** (dispatches, copies, fills), each D3D12 barrier becomes an encoder
//!   barrier before the next command, and so does a copy or fill to a destination an earlier copy
//!   in the same encoder wrote.
//! - Consecutive barrier records coalesce: the pending masks are or-ed and emitted once, before the
//!   next command of the encoder; an encoder end drops them (the next open's queue barrier covers
//!   them).
//!
//! `VMMATE_D3D12_MTL4_BARRIERS` (S6): `exact` (default) maps D3D12 states to stage masks
//! ([`state_stages`]), merges pending producer and consumer stages per batch, drops
//! transitions between two read-only states ([`orders_nothing`]). `full` (the kill switch)
//! treats every barrier as All → All, so every barrier inside a pass ends it.

use vmmate_gpucmd::cmd12;

use super::d3d::{barrier_flags, state};
use super::enc::Stages;

/// One legacy D3D12 barrier as the policy sees it (from [`cmd12::Barrier`] by [`Bar::of`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bar {
    Transition {
        res: u32,
        before: u32,
        after: u32,
    },
    /// `res` 0: every UAV access.
    Uav {
        res: u32,
    },
    /// 0: any placed resource.
    Aliasing {
        before: u32,
        after: u32,
    },
}

impl Bar {
    /// The barrier a record entry orders, or None for the begin half of a split barrier (its end
    /// half, `END_ONLY`, is the barrier). Scope is the whole resource: the subresource is ignored,
    /// which orders more than D3D12 asks for, never less. Err: an unknown kind.
    pub(crate) fn of(b: &cmd12::Barrier) -> Result<Option<Bar>, &'static str> {
        if b.flags & barrier_flags::BEGIN_ONLY != 0 {
            return Ok(None);
        }
        Ok(Some(match b.kind {
            cmd12::barrier::TRANSITION => Bar::Transition {
                res: b.resource,
                before: b.before,
                after: b.after,
            },
            cmd12::barrier::UAV => Bar::Uav { res: b.resource },
            cmd12::barrier::ALIASING => Bar::Aliasing {
                before: b.resource,
                after: b.after_resource,
            },
            _ => return Err("barrier kind"),
        }))
    }
}

/// `VMMATE_D3D12_MTL4_BARRIERS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BarrierMode {
    Full,
    Exact,
}

impl BarrierMode {
    pub(crate) fn from_env() -> BarrierMode {
        static MODE: std::sync::OnceLock<BarrierMode> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| {
            BarrierMode::parse(
                vmmate_brand::var("VMMATE_D3D12_MTL4_BARRIERS")
                    .ok()
                    .as_deref(),
            )
        })
    }

    pub(crate) fn parse(v: Option<&str>) -> BarrierMode {
        match v {
            Some("full") => BarrierMode::Full,
            _ => BarrierMode::Exact,
        }
    }
}

/// The Metal stages that touch a resource in the D3D12 state `s` (a combination of bits).
pub(crate) fn state_stages(s: u32) -> Stages {
    use state::*;
    if s == COMMON {
        return Stages::GPU;
    }
    let shaders =
        Stages::VERTEX | Stages::FRAGMENT | Stages::DISPATCH | Stages::OBJECT | Stages::MESH;
    let non_pixel = Stages::VERTEX | Stages::DISPATCH | Stages::OBJECT | Stages::MESH;
    // ClearUnorderedAccessView is a fill (Blit); ResolveQueryData writes its COPY_DEST buffer
    // with a kernel (Dispatch)
    let copy = Stages::BLIT | Stages::DISPATCH;
    let table: [(u32, Stages); 15] = [
        (VERTEX_AND_CONSTANT_BUFFER, shaders),
        (INDEX_BUFFER, Stages::VERTEX),
        (RENDER_TARGET, Stages::FRAGMENT),
        (UNORDERED_ACCESS, shaders | Stages::BLIT),
        (DEPTH_WRITE, Stages::FRAGMENT),
        (DEPTH_READ, Stages::FRAGMENT),
        (NON_PIXEL_SHADER_RESOURCE, non_pixel),
        (PIXEL_SHADER_RESOURCE, Stages::FRAGMENT),
        (STREAM_OUT, Stages::VERTEX),
        (INDIRECT_ARGUMENT, non_pixel),
        (COPY_DEST, copy),
        (COPY_SOURCE, copy),
        (RESOLVE_DEST, Stages::FRAGMENT | Stages::BLIT),
        (RESOLVE_SOURCE, Stages::FRAGMENT | Stages::BLIT),
        (SHADING_RATE_SOURCE, Stages::FRAGMENT),
    ];
    let mut out = Stages::NONE;
    let mut known = 0;
    for (bit, st) in table {
        if s & bit != 0 {
            out |= st;
            known |= bit;
        }
    }
    if s & !known != 0 {
        out |= Stages::GPU;
    }
    out
}

/// The D3D12 states no GPU work writes in.
const READ_ONLY: u32 = state::VERTEX_AND_CONSTANT_BUFFER
    | state::INDEX_BUFFER
    | state::DEPTH_READ
    | state::NON_PIXEL_SHADER_RESOURCE
    | state::PIXEL_SHADER_RESOURCE
    | state::INDIRECT_ARGUMENT
    | state::COPY_SOURCE
    | state::RESOLVE_SOURCE
    | state::SHADING_RATE_SOURCE;

/// Whether barrier `b` orders nothing in exact mode: a transition between two read-only states (no
/// write on either side, and Metal has no layouts). COMMON is not read-only (a promoted write).
pub(crate) fn orders_nothing(mode: BarrierMode, b: &Bar) -> bool {
    let read_only = |s: u32| s != state::COMMON && s & !READ_ONLY == 0;
    mode == BarrierMode::Exact
        && matches!(*b, Bar::Transition { before, after, .. } if read_only(before) && read_only(after))
}

/// The producer (`after`) and consumer (`before`) stages of a barrier batch.
pub(crate) fn batch_masks(mode: BarrierMode, batch: &[Bar]) -> (Stages, Stages) {
    if mode == BarrierMode::Full {
        return (Stages::GPU, Stages::GPU);
    }
    let uav = state_stages(state::UNORDERED_ACCESS);
    let (mut after, mut before) = (Stages::NONE, Stages::NONE);
    for b in batch {
        match *b {
            Bar::Transition {
                before: s0,
                after: s1,
                ..
            } => {
                after |= state_stages(s0);
                before |= state_stages(s1);
            }
            Bar::Uav { .. } => {
                after |= uav;
                before |= uav;
            }
            Bar::Aliasing { .. } => {
                after |= Stages::GPU;
                before |= Stages::GPU;
            }
        }
    }
    (after, before)
}

/// Whether a barrier cannot be ordered inside one render pass (M4): fragment work before
/// vertex, object or mesh work.
pub(crate) fn splits_pass(after: Stages, before: Stages) -> bool {
    after.intersects(Stages::FRAGMENT) && before.intersects(Stages::PRE_RASTER)
}

/// The resource ids a barrier batch names (0 = any).
pub(crate) fn batch_resources(batch: &[Bar]) -> impl Iterator<Item = u32> + '_ {
    batch
        .iter()
        .flat_map(|b| match *b {
            Bar::Transition { res, .. } | Bar::Uav { res } => [res, u32::MAX],
            Bar::Aliasing { before, after } => [before, after],
        })
        .filter(|&r| r != u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parse() {
        assert_eq!(
            BarrierMode::parse(None),
            BarrierMode::Exact,
            "S6: exact by default"
        );
        assert_eq!(BarrierMode::parse(Some("exact")), BarrierMode::Exact);
        assert_eq!(BarrierMode::parse(Some("full")), BarrierMode::Full);
        assert_eq!(
            BarrierMode::parse(Some("FULL")),
            BarrierMode::Exact,
            "only the full spelling kills it"
        );
    }

    #[test]
    fn state_table() {
        assert_eq!(state_stages(state::RENDER_TARGET), Stages::FRAGMENT);
        assert_eq!(
            state_stages(state::COPY_DEST),
            Stages::BLIT | Stages::DISPATCH,
            "ResolveQueryData writes COPY_DEST with a kernel"
        );
        assert!(
            state_stages(state::UNORDERED_ACCESS).intersects(Stages::BLIT),
            "ClearUnorderedAccessView is a fill"
        );
        assert_eq!(state_stages(state::COMMON), Stages::GPU);
        assert_eq!(state_stages(state::INDEX_BUFFER), Stages::VERTEX);
        let srv = state_stages(state::NON_PIXEL_SHADER_RESOURCE);
        assert!(
            srv.intersects(Stages::MESH) && srv.intersects(Stages::OBJECT),
            "M4: object|mesh join the masks"
        );
        assert!(!srv.intersects(Stages::FRAGMENT));
        // GENERIC_READ is a union of read states.
        let generic = state_stages(0xac3);
        assert!(generic.intersects(Stages::BLIT) && generic.intersects(Stages::FRAGMENT));
        // An unknown bit is treated as every stage.
        assert_eq!(state_stages(0x8000_0000), Stages::GPU);
    }

    #[test]
    fn exact_masks_and_pass_split() {
        let rt_to_srv = [Bar::Transition {
            res: 7,
            before: state::RENDER_TARGET,
            after: state::PIXEL_SHADER_RESOURCE,
        }];
        let (a, b) = batch_masks(BarrierMode::Exact, &rt_to_srv);
        assert_eq!((a, b), (Stages::FRAGMENT, Stages::FRAGMENT));
        assert!(
            !splits_pass(a, b),
            "fragment → fragment orders inside a pass"
        );
        let rt_to_vs = [Bar::Transition {
            res: 7,
            before: state::RENDER_TARGET,
            after: state::NON_PIXEL_SHADER_RESOURCE,
        }];
        let (a, b) = batch_masks(BarrierMode::Exact, &rt_to_vs);
        assert!(splits_pass(a, b), "fragment → vertex splits (M4)");
        let (a, b) = batch_masks(BarrierMode::Full, &rt_to_srv);
        assert!(splits_pass(a, b), "full mode: every barrier is all → all");
        let uav = [Bar::Uav { res: 3 }];
        assert!(splits_pass(
            batch_masks(BarrierMode::Exact, &uav).0,
            batch_masks(BarrierMode::Exact, &uav).1
        ));
        let ids: Vec<u32> = batch_resources(&[
            Bar::Uav { res: 3 },
            Bar::Aliasing {
                before: 0,
                after: 9,
            },
        ])
        .collect();
        assert_eq!(ids, [3, 0, 9]);
    }

    #[test]
    fn read_to_read_orders_nothing() {
        let t = |before, after| Bar::Transition {
            res: 1,
            before,
            after,
        };
        let srv = state::NON_PIXEL_SHADER_RESOURCE | state::PIXEL_SHADER_RESOURCE;
        let x = BarrierMode::Exact;
        assert!(orders_nothing(x, &t(state::PIXEL_SHADER_RESOURCE, srv)));
        assert!(
            orders_nothing(x, &t(0xac3, state::COPY_SOURCE)),
            "GENERIC_READ"
        );
        assert!(
            !orders_nothing(x, &t(state::COMMON, srv)),
            "COMMON may be a promoted write"
        );
        assert!(!orders_nothing(x, &t(srv, state::COMMON)));
        assert!(!orders_nothing(x, &t(state::RENDER_TARGET, srv)));
        assert!(
            !orders_nothing(x, &t(srv, state::UNORDERED_ACCESS)),
            "write after read"
        );
        assert!(!orders_nothing(x, &Bar::Uav { res: 1 }));
        assert!(
            !orders_nothing(BarrierMode::Full, &t(srv, srv)),
            "full keeps every barrier"
        );
    }
}
