//! D3D12 command lists on Metal 4, front half (docs/designs/d3d12-mtl4.md §5.3,
//! §5.8, §13): the switch, why a list falls back to the replay, the dry-run counters, and the
//! submission runs. Host-testable: the COM side (`com/d3d12/native12.rs`) maps each recorded
//! command to an [`Op`].
//!
//! A list is native unless it holds an ExecuteIndirect the GPU cannot read in place, stream output,
//! CPU timestamps, a copy touching CPU memory that is not read in place, a pipeline whose shaders
//! have no root-binding translation (DXBC until stage S4), an upscale, an object without an
//! executor id, or what the executor does not advertise yet ([`Caps`], stage S5): predication,
//! GPU queries, a suspending or resuming render pass (M5); a COMPUTE queue's lists stay on the
//! replay only while they run on async lane 1 and the executor does not order an Execute12 there
//! (M7, keyed on the lane since S5b). Classification is per list: legacy and
//! native lists of one ExecuteCommandLists run in submission order.
//!
//! Until the executor runs native lists (S3) nothing is sent: [`COUNTS`] only says what would have
//! gone native (`d12n_would_native` / `d12n_would_fallback{cause}`, logged beside the
//! `VMMATE_D3D_PROFILE` line and at device release) so coverage work can follow real titles.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

pub use crate::parscan::Mem;

/// `VMMATE_D3D12_MTL4`: native lists on Metal 4 (default on; `0` = today's replay for every
/// list, and no dry-run counting).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| enabled_of(std::env::var("VMMATE_D3D12_MTL4").ok().as_deref()))
}

fn enabled_of(v: Option<&str>) -> bool {
    v != Some("0")
}

/// Why a list replays instead of going native.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Cause {
    Predication,
    /// ExecuteIndirect on the CPU route (arguments the GPU cannot read in place).
    CpuIndirect,
    StreamOutput,
    /// Timestamps or query resolves written on the CPU.
    CpuTimestamp,
    /// GPU occlusion queries, GPU timestamps or their resolves, without [`Caps::queries`].
    Query,
    /// A copy or resolve into or out of CPU memory that is not read in place.
    CpuCopy,
    /// A pipeline whose shaders have no root-binding translation (DXBC until S4).
    Shader,
    /// A suspending or resuming render pass (until S5, M5).
    SuspendResume,
    /// A COMPUTE-queue list on async lane 1 without [`Caps::lane1`] (M7).
    ComputeQueue,
    /// A descriptor heap the executor does not mirror (L6).
    UnmirroredHeap,
    Upscale,
    /// An object without an executor id.
    MissingId,
    /// The device's arena pages or ack slots are spent.
    Arena,
    /// A record the Cmd12 writer refused (a front bug).
    Invalid,
    /// An upload buffer was refused in place on this device: native lists are off (H4).
    Refused,
    /// The list object is not proven native yet: this close is sent as a check (the executor's
    /// dry run) and replays.
    Check,
    /// The executor refused the list object (a failed check or a lost execution): it replays
    /// until its hold ends and a check passes.
    Executor,
    /// At Execute: a pipeline the list binds is still building (or the executor refused it).
    PsoBuilding,
    /// ClearRenderTargetView / ClearDepthStencilView with partial rectangles.
    ClearRects,
}

pub const CAUSES: usize = 19;

/// Every [`Cause`], by discriminant.
pub const ALL_CAUSES: [Cause; CAUSES] = [
    Cause::Predication,
    Cause::CpuIndirect,
    Cause::StreamOutput,
    Cause::CpuTimestamp,
    Cause::Query,
    Cause::CpuCopy,
    Cause::Shader,
    Cause::SuspendResume,
    Cause::ComputeQueue,
    Cause::UnmirroredHeap,
    Cause::Upscale,
    Cause::MissingId,
    Cause::Arena,
    Cause::Invalid,
    Cause::Refused,
    Cause::Check,
    Cause::Executor,
    Cause::PsoBuilding,
    Cause::ClearRects,
];

const _: () = {
    assert!(Cause::ClearRects as usize + 1 == CAUSES);
    let mut i = 0;
    while i < CAUSES {
        assert!(ALL_CAUSES[i] as usize == i);
        i += 1;
    }
};

impl Cause {
    /// The cause's counter and log name.
    pub const fn name(self) -> &'static str {
        match self {
            Cause::Predication => "predication",
            Cause::CpuIndirect => "cpu-indirect",
            Cause::StreamOutput => "stream-output",
            Cause::CpuTimestamp => "cpu-timestamp",
            Cause::Query => "query",
            Cause::CpuCopy => "cpu-copy",
            Cause::Shader => "shader",
            Cause::SuspendResume => "suspend-resume",
            Cause::ComputeQueue => "compute-queue",
            Cause::UnmirroredHeap => "unmirrored-heap",
            Cause::Upscale => "upscale",
            Cause::MissingId => "missing-id",
            Cause::Arena => "arena",
            Cause::Invalid => "invalid",
            Cause::Refused => "inplace-refused",
            Cause::Check => "check",
            Cause::Executor => "executor-refused",
            Cause::PsoBuilding => "pso-building",
            Cause::ClearRects => "clear-rects",
        }
    }
}

/// What the executor runs natively beyond the S3 base, from its hello bits (stage S5). No
/// executor sets them yet, so the lists that need them replay and no early wake goes out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps {
    /// `hello_flags::D3D12_MTL4_QUERIES`: GPU occlusion queries and timestamps, and their resolves.
    pub queries: bool,
    /// `hello_flags::D3D12_MTL4_PREDICATION`: SetPredication.
    pub predication: bool,
    /// `hello_flags::D3D12_MTL4_SUSPEND`: suspending and resuming render passes (M5).
    pub suspend_resume: bool,
    /// `hello_flags::D3D12_MTL4_EARLY`: encode-ahead from `ListClosed` (§5.7), so Close wakes
    /// the executor.
    pub early_encode: bool,
    /// The device runs async compute lanes (`Core::lanes`): a COMPUTE queue is lane 1. Not a
    /// hello bit: the device sets it ([`Caps::on_lanes`]).
    pub lanes: bool,
    /// `hello_flags::D3D12_MTL4_LANES`: an Execute12 inside a lane-1 bracket is ordered with
    /// that lane (S5b, M7), so lists on lane 1 may go native.
    pub lane1: bool,
}

impl Caps {
    /// The capabilities hello `flags` name (none without `hello_flags::D3D12_MTL4`).
    pub fn of(flags: u32) -> Caps {
        use vmmate_gpucmd::hello_flags as f;
        let on = |bit: u32| flags & f::D3D12_MTL4 != 0 && flags & bit != 0;
        Caps {
            queries: on(f::D3D12_MTL4_QUERIES),
            predication: on(f::D3D12_MTL4_PREDICATION),
            suspend_resume: on(f::D3D12_MTL4_SUSPEND),
            early_encode: on(f::D3D12_MTL4_EARLY),
            lanes: false,
            lane1: on(f::D3D12_MTL4_LANES),
        }
    }

    /// These capabilities on a device that runs async compute lanes or not.
    pub fn on_lanes(self, lanes: bool) -> Caps {
        Caps { lanes, ..self }
    }

    /// Whether lists of a queue whose async lane byte is `lane` (`asyncq::lane_byte`; 0 without
    /// lanes) may go native: anything but lane 1, and lane 1 when the executor orders it there
    /// (the lane decides, not the queue's type).
    pub fn lane_native(self, lane: u8) -> bool {
        lane & !vmmate_gpucmd::asyncq::LANE_EAGER != vmmate_gpucmd::asyncq::COMPUTE || self.lane1
    }
}

/// D3D12_RENDER_PASS_FLAG_SUSPENDING_PASS.
pub const PASS_SUSPENDING: u32 = 2;
/// D3D12_RENDER_PASS_FLAG_RESUMING_PASS.
pub const PASS_RESUMING: u32 = 4;
/// D3D12_RENDER_PASS_FLAG_SUSPENDING_PASS | RESUMING_PASS.
pub const PASS_SUSPEND_RESUME: u32 = PASS_SUSPENDING | PASS_RESUMING;
/// D3D12_COMMAND_LIST_TYPE_COMPUTE.
pub const LIST_COMPUTE: i32 = 2;

/// A recorded command as the classification sees it.
pub enum Op<'a, T> {
    /// Keeps its list on the replay whatever it touches.
    Fallback(Cause),
    /// ExecuteIndirect: `gpu` when a GPU route reads the arguments in place.
    Indirect { gpu: bool },
    /// A copy or resolve (a buffer footprint is its buffer).
    Copy { dst: Mem, src: Mem },
    /// SetPredication.
    Predicate,
    /// A GPU-counted occlusion query or a GPU timestamp (its heap has an executor buffer), or the
    /// resolve of such queries into `dst`.
    Query { dst: Mem },
    /// SetPipelineState: whether its shaders have a root-binding translation.
    Pso { root_binding: bool },
    /// BeginRenderPass with these D3D12_RENDER_PASS_FLAGS.
    Pass { flags: u32 },
    /// A bundle's commands.
    Bundle(&'a [T]),
    /// Anything else (state, draws, dispatches, clears, barriers...).
    Other,
}

/// Why `op` keeps its list on the replay with an executor that runs `caps` (None: native).
pub fn why<T>(op: Op<'_, T>, caps: Caps, map: &impl Fn(&T) -> Op<'_, T>) -> Option<Cause> {
    match op {
        Op::Fallback(c) => Some(c),
        Op::Predicate => (!caps.predication).then_some(Cause::Predication),
        Op::Query { .. } if !caps.queries => Some(Cause::Query),
        Op::Query { dst } => (dst != Mem::Gpu).then_some(Cause::CpuCopy),
        Op::Indirect { gpu } => (!gpu).then_some(Cause::CpuIndirect),
        Op::Copy { dst, src } => {
            (!(dst == Mem::Gpu && matches!(src, Mem::Gpu | Mem::Upload))).then_some(Cause::CpuCopy)
        }
        Op::Pso { root_binding } => (!root_binding).then_some(Cause::Shader),
        Op::Pass { flags } => (flags & PASS_SUSPEND_RESUME != 0 && !caps.suspend_resume)
            .then_some(Cause::SuspendResume),
        Op::Bundle(cmds) => cmds.iter().find_map(|c| why(map(c), caps, map)),
        Op::Other => None,
    }
}

/// Whether a list of D3D12_COMMAND_LIST_TYPE `ty` may go native on an executor that runs `caps`
/// (Err: the first cause), each command mapped by `map`. A COMPUTE list runs on its queue's lane:
/// lane 1 with async lanes ([`Caps::lanes`]), else lane 0 like a direct one.
pub fn classify<T>(
    ty: i32,
    cmds: &[T],
    caps: Caps,
    map: impl Fn(&T) -> Op<'_, T>,
) -> Result<(), Cause> {
    let kind = vmmate_gpucmd::asyncq::QueueKind::from_d3d12(ty);
    if !caps.lane_native(vmmate_gpucmd::asyncq::lane_for(kind, caps.lanes)) {
        return Err(Cause::ComputeQueue);
    }
    cmds.iter()
        .find_map(|c| why(map(c), caps, &map))
        .map_or(Ok(()), Err)
}

/// Process-wide list counts by outcome.
pub struct Counts {
    native: AtomicU64,
    fallback: [AtomicU64; CAUSES],
}

impl Counts {
    pub const fn new() -> Counts {
        Counts {
            native: AtomicU64::new(0),
            fallback: [const { AtomicU64::new(0) }; CAUSES],
        }
    }

    /// Counts one closed list's outcome.
    pub fn add(&self, r: Result<(), Cause>) {
        match r {
            Ok(()) => &self.native,
            Err(c) => &self.fallback[c as usize],
        }
        .fetch_add(1, Relaxed);
    }

    /// `d3d12-mtl4: d12n_would_native=N d12n_would_fallback{cause}=N ...` (totals since start;
    /// None before any list closed).
    pub fn line(&self) -> Option<String> {
        let native = self.native.load(Relaxed);
        let mut out = format!("d3d12-mtl4: d12n_would_native={native}");
        let mut any = native > 0;
        for c in ALL_CAUSES {
            let n = self.fallback[c as usize].load(Relaxed);
            if n > 0 {
                let name = c.name();
                out.push_str(&format!(" d12n_would_fallback{{{name}}}={n}"));
                any = true;
            }
        }
        any.then_some(out)
    }
}

impl Default for Counts {
    fn default() -> Self {
        Counts::new()
    }
}

/// The process's closed lists by outcome (dry run under the replay).
pub static COUNTS: Counts = Counts::new();

/// One device's native-path state: the in-place refusal latch (H4) and which fallback causes
/// were logged.
#[derive(Default)]
pub struct Device12 {
    refused: AtomicBool,
    /// The executor stored the device word: it runs no more native lists here.
    executor: AtomicBool,
    logged: AtomicU32,
}

impl Device12 {
    pub const fn new() -> Device12 {
        Device12 {
            refused: AtomicBool::new(false),
            executor: AtomicBool::new(false),
            logged: AtomicU32::new(0),
        }
    }

    /// The executor turned native lists off on this device (latched).
    pub fn executor_off(&self) {
        self.executor.store(true, Relaxed);
    }

    /// An upload buffer of this device was refused in place: native lists are off for good.
    /// Some(line) the first time (log it once).
    pub fn refuse(&self) -> Option<&'static str> {
        (!self.refused.swap(true, Relaxed)).then_some(
            "d3d12-mtl4: an upload buffer was refused in place: native lists off for this device",
        )
    }

    pub fn refused(&self) -> bool {
        self.refused.load(Relaxed)
    }

    /// The device-wide cause that keeps every list on the replay, if any.
    pub fn off(&self) -> Option<Cause> {
        if self.refused() {
            Some(Cause::Refused)
        } else {
            self.executor.load(Relaxed).then_some(Cause::Executor)
        }
    }

    /// Counts a list's outcome; Some(line) the first time a cause falls a list back on this
    /// device (log it once).
    pub fn note(&self, r: Result<(), Cause>) -> Option<String> {
        COUNTS.add(r);
        let c = r.err()?;
        let bit = 1u32 << (c as u32);
        (self.logged.fetch_or(bit, Relaxed) & bit == 0)
            .then(|| format!("d3d12-mtl4: list fallback ({})", c.name()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    enum C {
        Draw,
        Pred,
        Indirect(bool),
        Copy(Mem, Mem),
        Pso(bool),
        Pass(u32),
        Predicate,
        Query(Mem),
        Bundle(Vec<C>),
    }

    const NONE: Caps = Caps {
        queries: false,
        predication: false,
        suspend_resume: false,
        early_encode: false,
        lanes: false,
        lane1: false,
    };

    fn map(c: &C) -> Op<'_, C> {
        match c {
            C::Draw => Op::Other,
            C::Pred => Op::Fallback(Cause::Predication),
            C::Indirect(g) => Op::Indirect { gpu: *g },
            C::Copy(d, s) => Op::Copy { dst: *d, src: *s },
            C::Pso(r) => Op::Pso { root_binding: *r },
            C::Pass(f) => Op::Pass { flags: *f },
            C::Predicate => Op::Predicate,
            C::Query(d) => Op::Query { dst: *d },
            C::Bundle(v) => Op::Bundle(v),
        }
    }

    #[test]
    fn causes() {
        use Mem::*;
        let ok = [
            C::Pso(true),
            C::Draw,
            C::Indirect(true),
            C::Copy(Gpu, Upload),
            C::Copy(Gpu, Gpu),
            C::Pass(1),
            C::Bundle(vec![C::Draw]),
        ];
        assert_eq!(classify(0, &ok, NONE, map), Ok(()));
        assert_eq!(classify(3, &ok, NONE, map), Ok(()), "copy queues go native");
        assert_eq!(
            classify(LIST_COMPUTE, &ok, NONE, map),
            Ok(()),
            "without async lanes a compute queue is lane 0 (review LOW-G)"
        );
        let lanes = NONE.on_lanes(true);
        assert_eq!(
            classify(LIST_COMPUTE, &ok, lanes, map),
            Err(Cause::ComputeQueue),
            "lane 1 on an executor that does not order it (M7)"
        );
        assert_eq!(
            classify(0, &ok, lanes, map),
            Ok(()),
            "direct queues stay lane 0"
        );
        assert_eq!(classify(3, &ok, lanes, map), Ok(()), "copy queues too");
        let lane1 = Caps {
            lane1: true,
            ..lanes
        };
        assert_eq!(classify(LIST_COMPUTE, &ok, lane1, map), Ok(()), "S5b");
        let cases: [(C, Cause); 11] = [
            (C::Pred, Cause::Predication),
            (C::Indirect(false), Cause::CpuIndirect),
            (C::Copy(Cpu, Gpu), Cause::CpuCopy),
            (C::Copy(Gpu, Cpu), Cause::CpuCopy),
            (C::Copy(Upload, Gpu), Cause::CpuCopy),
            (C::Pso(false), Cause::Shader),
            (C::Pass(4), Cause::SuspendResume),
            (C::Bundle(vec![C::Draw, C::Pass(2)]), Cause::SuspendResume),
            (C::Predicate, Cause::Predication),
            (C::Query(Gpu), Cause::Query),
            (C::Bundle(vec![C::Query(Cpu)]), Cause::Query),
        ];
        for (c, want) in cases {
            assert_eq!(classify(0, &[C::Draw, c, C::Pred], NONE, map), Err(want));
        }
    }

    #[test]
    fn caps_gate_their_paths() {
        use Mem::*;
        let all = Caps::of(u32::MAX);
        assert!(all.queries && all.predication && all.suspend_resume && all.early_encode);
        assert!(
            all.lane1 && !all.lanes,
            "lanes come from the device, not the hello"
        );
        let gated = [
            C::Predicate,
            C::Query(Gpu),
            C::Pass(2),
            C::Pass(4 | 1),
            C::Pass(6),
        ];
        for c in &gated {
            assert!(classify(0, std::slice::from_ref(c), NONE, map).is_err());
        }
        assert_eq!(classify(0, &gated, all, map), Ok(()));
        assert_eq!(
            classify(0, &[C::Query(Cpu)], all, map),
            Err(Cause::CpuCopy),
            "a resolve into CPU memory stays on the replay"
        );
        assert_eq!(classify(0, &[C::Pred], all, map), Err(Cause::Predication));
        assert_eq!(
            classify(LIST_COMPUTE, &[C::Draw], all.on_lanes(true), map),
            Ok(())
        );
        assert_eq!(
            classify(
                LIST_COMPUTE,
                &[C::Draw],
                Caps {
                    lane1: false,
                    ..all.on_lanes(true)
                },
                map
            ),
            Err(Cause::ComputeQueue)
        );
        let one = |c: &[C], caps: Caps| classify(0, c, caps, map);
        let q = Caps {
            queries: true,
            ..NONE
        };
        assert_eq!(one(&[C::Query(Gpu)], q), Ok(()));
        assert_eq!(
            one(&[C::Query(Gpu), C::Predicate], q),
            Err(Cause::Predication)
        );
        let p = Caps {
            predication: true,
            ..NONE
        };
        assert_eq!(
            one(&[C::Predicate, C::Pass(2)], p),
            Err(Cause::SuspendResume)
        );
        let sr = Caps {
            suspend_resume: true,
            ..NONE
        };
        assert_eq!(one(&[C::Pass(6), C::Query(Gpu)], sr), Err(Cause::Query));
    }

    #[test]
    fn caps_of_hello_flags() {
        use vmmate_gpucmd::hello_flags as f;
        assert_eq!(Caps::of(0), NONE);
        assert_eq!(Caps::of(f::D3D12_MTL4), NONE);
        assert_eq!(
            Caps::of(!f::D3D12_MTL4),
            NONE,
            "the S5 bits mean nothing without D3D12_MTL4"
        );
        let base = f::D3D12_MTL4;
        assert_eq!(
            Caps::of(base | f::D3D12_MTL4_QUERIES),
            Caps {
                queries: true,
                ..NONE
            }
        );
        assert_eq!(
            Caps::of(base | f::D3D12_MTL4_PREDICATION),
            Caps {
                predication: true,
                ..NONE
            }
        );
        assert_eq!(
            Caps::of(base | f::D3D12_MTL4_SUSPEND),
            Caps {
                suspend_resume: true,
                ..NONE
            }
        );
        assert_eq!(
            Caps::of(base | f::D3D12_MTL4_EARLY),
            Caps {
                early_encode: true,
                ..NONE
            }
        );
        assert_eq!(
            Caps::of(base | f::D3D12_MTL4_LANES),
            Caps {
                lane1: true,
                ..NONE
            }
        );
        assert_eq!(Caps::of(f::D3D12_MTL4_LANES), NONE);
    }

    #[test]
    fn the_lane_decides_not_the_queue_type() {
        use vmmate_gpucmd::asyncq::{COMPUTE, DIRECT, LANE_EAGER, lane_byte};
        let lanes = NONE.on_lanes(true);
        assert!(lanes.lane_native(DIRECT) && lanes.lane_native(DIRECT | LANE_EAGER));
        assert!(!lanes.lane_native(COMPUTE) && !lanes.lane_native(COMPUTE | LANE_EAGER));
        let lane1 = Caps {
            lane1: true,
            ..lanes
        };
        assert!(lane1.lane_native(COMPUTE | LANE_EAGER));
        assert_eq!(lane_byte(COMPUTE, true), COMPUTE | LANE_EAGER);
    }

    #[test]
    fn switch_values() {
        assert!(enabled_of(None));
        assert!(enabled_of(Some("1")));
        assert!(!enabled_of(Some("0")));
    }

    #[test]
    fn counts_and_log_once() {
        let c = Counts::new();
        assert_eq!(c.line(), None);
        c.add(Ok(()));
        c.add(Err(Cause::Shader));
        c.add(Err(Cause::Shader));
        assert_eq!(
            c.line().unwrap(),
            "d3d12-mtl4: d12n_would_native=1 d12n_would_fallback{shader}=2"
        );
        let d = Device12::new();
        assert!(d.note(Ok(())).is_none());
        assert_eq!(
            d.note(Err(Cause::Shader)).unwrap(),
            "d3d12-mtl4: list fallback (shader)"
        );
        assert!(d.note(Err(Cause::Shader)).is_none());
        assert!(d.note(Err(Cause::Arena)).is_some());
        assert_eq!(d.off(), None);
        assert!(d.refuse().is_some());
        assert!(d.refuse().is_none());
        assert_eq!(d.off(), Some(Cause::Refused));
        let mut names: Vec<&str> = ALL_CAUSES.iter().map(|c| c.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), CAUSES, "one name per cause");
        d.executor_off();
        assert_eq!(
            d.off(),
            Some(Cause::Refused),
            "the first latch names the cause"
        );
        let e = Device12::new();
        e.executor_off();
        assert_eq!(e.off(), Some(Cause::Executor));
    }
}
