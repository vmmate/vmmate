//! D3D11 indirect draw and dispatch arguments (ID3D11DeviceContext::DrawInstancedIndirect,
//! DrawIndexedInstancedIndirect, DispatchIndirect): where they lie in the argument buffer and
//! what they say. Platform-free (host-tested).
//!
//! The layouts are D3D11_DRAW_INSTANCED_INDIRECT_ARGS (16 bytes) and
//! D3D11_DRAW_INDEXED_INSTANCED_INDIRECT_ARGS (20 bytes), little-endian u32s with a signed
//! BaseVertexLocation. Metal's MTLDrawPrimitivesIndirectArguments and
//! MTLDrawIndexedPrimitivesIndirectArguments have the same fields in the same order (baseVertex
//! is an int32 as well), and both APIs want the offset 4-byte aligned, so an executor-side
//! indirect draw can read the app's buffer as it is. By default the GPU reads the arguments
//! (protocol 1.24, `Recorder::draw_indirect`) unless a [`Fallback`] applies; with
//! `VMMATE_D3D11_GPU_INDIRECT=0` (the kill switch) they are read back on the CPU and run as the
//! direct draw (`com.rs`). See docs/designs/d3d11-indirect.md.

/// D3D11_DRAW_INSTANCED_INDIRECT_ARGS.
pub const DRAW_LEN: u32 = 16;
/// D3D11_DRAW_INDEXED_INSTANCED_INDIRECT_ARGS.
pub const DRAW_INDEXED_LEN: u32 = 20;
/// Three thread-group counts.
pub const DISPATCH_LEN: u32 = 12;

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// `VMMATE_D3D11_GPU_INDIRECT`: 1 (or 2, which the executor runs by reading
/// the arguments itself) records indirect draws for the GPU to read; `0` is the kill switch
/// (the readback); any other value than 0, 1 and 2 is ignored, as unset is: [`DEFAULT_ON`]. The
/// controller and the menu-bar app forward digits only, so a non-digit value never reaches here
/// through them, and a direct environment reads the same.
pub fn gpu_indirect() -> bool {
    #[cfg(test)]
    if let Some(v) = FORCE.with(std::cell::Cell::get) {
        return v;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        switch_on(
            vmmate_brand::var("VMMATE_D3D11_GPU_INDIRECT")
                .ok()
                .as_deref(),
            DEFAULT_ON,
        )
    })
}

/// The switch's value when unset: on (the all-on rule, 17 Nov). On r57 with `=1`:
/// Spaceship B/A 1.167 (8 clean ABBA pairs, gi2-ssh-m71), FFXV 1.918 (6 pairs, scene proof in
/// every arm, scene 13 % sooner, no crash, gi2-ffxv-m71), `rb_statistics` 0. Its FFXV
/// critical-section timeouts (3-4 per run, all in loading) came from a ring-space wait under the
/// recorder lock, which `VMMATE_RING_SPACE_WAIT` (on by default) moves out of the lock;
/// `=0` is the kill switch (docs/designs/d3d11-indirect.md, "Status").
const DEFAULT_ON: bool = true;

#[cfg(test)]
thread_local! {
    static FORCE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static FORCE_RESCUE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Tests: [`gpu_indirect`] on this thread (None: the environment's), so a test pins its route
/// without an environment write that tests running beside it would see.
#[cfg(all(test, windows))]
pub(crate) fn force(on: Option<bool>) {
    FORCE.with(|f| f.set(on));
}

/// Tests: whether this thread pinned [`gpu_indirect`] ([`force`]).
#[cfg(all(test, windows))]
pub(crate) fn pinned() -> bool {
    FORCE.with(std::cell::Cell::get).is_some()
}

/// Tests: [`rescue`] on this thread (None: the environment's), as [`force`].
#[cfg(all(test, windows))]
pub(crate) fn force_rescue(on: Option<bool>) {
    FORCE_RESCUE.with(|f| f.set(on));
}

/// Tests: whether this thread pinned [`rescue`] ([`force_rescue`]).
#[cfg(all(test, windows))]
pub(crate) fn rescue_pinned() -> bool {
    FORCE_RESCUE.with(std::cell::Cell::get).is_some()
}

fn switch_on(v: Option<&str>, default: bool) -> bool {
    match v {
        Some("0") => false,
        Some("1" | "2") => true,
        _ => default,
    }
}

/// `VMMATE_D3D11_INDIRECT_RESCUE`: an indirect draw whose argument readback failed goes to the
/// GPU route (`Recorder::indirect_readback_failed`) unless this is `0` (then it is dropped,
/// counted and logged, as before the rescue). On by default; independent of
/// [`gpu_indirect`], so `VMMATE_D3D11_GPU_INDIRECT=0` alone does not stop it.
pub fn rescue() -> bool {
    #[cfg(test)]
    if let Some(v) = FORCE_RESCUE.with(std::cell::Cell::get) {
        return v;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        rescue_on(
            std::env::var("VMMATE_D3D11_INDIRECT_RESCUE")
                .ok()
                .as_deref(),
        )
    })
}

pub(crate) fn rescue_on(v: Option<&str>) -> bool {
    v != Some("0")
}

/// Why an indirect draw's arguments are still read back with the switch on (defined beside
/// the recorder, whose source other crates' tests include).
pub use crate::recorder::IndirectFallback as Fallback;

/// Why an indirect draw whose argument readback failed was still handled (defined beside the
/// recorder).
pub use crate::recorder::IndirectReadbackFailure as ReadbackFailure;

/// The three indirect calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Dispatch,
    Draw,
    DrawIndexed,
}

impl Kind {
    pub const COUNT: usize = 3;
    const NAMES: [&'static str; Self::COUNT] = ["dispatch", "draw", "draw_indexed"];

    /// The ID3D11DeviceContext method (log lines).
    pub fn method(self) -> &'static str {
        match self {
            Kind::Dispatch => "DispatchIndirect",
            Kind::Draw => "DrawInstancedIndirect",
            Kind::DrawIndexed => "DrawIndexedInstancedIndirect",
        }
    }

    /// The argument bytes the call reads.
    pub fn args_len(self) -> u32 {
        match self {
            Kind::Dispatch => DISPATCH_LEN,
            Kind::Draw => DRAW_LEN,
            Kind::DrawIndexed => DRAW_INDEXED_LEN,
        }
    }
}

/// Where an indirect call went ([`Counts`]). Each call counts once under its route; a draw
/// whose readback failed counts again under one `Fail*` route, so those are a subset of the
/// readback routes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// Recorded for the GPU to read (every DispatchIndirect; draws with the switch on).
    Gpu,
    /// Arguments read back on the app thread (a wait for the GPU): the switch is off.
    ReadbackOff,
    /// Read back: the executor is older than protocol 1.24 ([`Fallback::Consumer`]).
    ReadbackConsumer,
    /// Read back: a stream-output object is bound ([`Fallback::StreamOutput`]).
    ReadbackStreamOutput,
    /// No executor: the arguments come from the buffer's CPU shadow (no wait); a dispatch
    /// is recorded with nothing to run it.
    Shadow,
    /// Refused (no buffer, unaligned, outside the buffer): nothing runs, as on D3D11.
    Refused,
    /// The readback ran in a deferred context's chunk (`VMMATE_D3D11_DEFERRED_PAR`): the
    /// chunk spoiled and the list replays serially, so the draw runs at ExecuteCommandList.
    FailChunk,
    /// The readback did not complete (fence timeout, upload heap full): the draw was
    /// recorded for the GPU to read instead.
    FailRescued,
    /// The command stream is broken (the executor is gone): nothing draws any more.
    FailBroken,
    /// The readback did not complete and the GPU route was not possible (an older executor
    /// or stream output): the draw was dropped.
    FailDropped,
    /// Read back with the switch on: a PIPELINE_STATISTICS query is open on the context, and
    /// only the readback route's direct draw is counted in it.
    ReadbackStatistics,
}

impl Route {
    pub const COUNT: usize = 11;
    pub const ALL: [Route; Self::COUNT] = [
        Route::Gpu,
        Route::ReadbackOff,
        Route::ReadbackConsumer,
        Route::ReadbackStreamOutput,
        Route::Shadow,
        Route::Refused,
        Route::FailChunk,
        Route::FailRescued,
        Route::FailBroken,
        Route::FailDropped,
        Route::ReadbackStatistics,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Route::Gpu => "gpu",
            Route::ReadbackOff => "rb_switch_off",
            Route::ReadbackConsumer => "rb_old_executor",
            Route::ReadbackStreamOutput => "rb_stream_output",
            Route::Shadow => "shadow",
            Route::Refused => "refused",
            Route::FailChunk => "fail_chunk",
            Route::FailRescued => "fail_rescued",
            Route::FailBroken => "fail_broken",
            Route::FailDropped => "fail_dropped",
            Route::ReadbackStatistics => "rb_statistics",
        }
    }

    /// The readback route of a producer fallback cause.
    pub fn readback(f: Fallback) -> Route {
        match f {
            Fallback::Consumer => Route::ReadbackConsumer,
            Fallback::StreamOutput => Route::ReadbackStreamOutput,
        }
    }

    /// The route of a failed readback's outcome.
    pub fn failed(f: ReadbackFailure) -> Route {
        match f {
            ReadbackFailure::Chunk => Route::FailChunk,
            ReadbackFailure::Rescued => Route::FailRescued,
            ReadbackFailure::Broken => Route::FailBroken,
            ReadbackFailure::Lost(_) | ReadbackFailure::RescueOff => Route::FailDropped,
        }
    }
}

/// Indirect calls by [`Kind`] and [`Route`] ([`COUNTS`] for the process).
pub struct Counts([[AtomicU64; Route::COUNT]; Kind::COUNT]);

impl Counts {
    #[allow(clippy::new_without_default, reason = "a const static's constructor")]
    pub const fn new() -> Counts {
        Counts([const { [const { AtomicU64::new(0) }; Route::COUNT] }; Kind::COUNT])
    }

    pub fn add(&self, kind: Kind, route: Route) {
        self.0[kind as usize][route as usize].fetch_add(1, Relaxed);
    }

    pub fn get(&self, kind: Kind, route: Route) -> u64 {
        self.0[kind as usize][route as usize].load(Relaxed)
    }

    /// `indirect calls: dispatch gpu=30; draw_indexed rb_switch_off=12 fail_rescued=1`
    /// (totals so far, non-zero routes only), or None before the first indirect call.
    pub fn line(&self) -> Option<String> {
        let mut out = String::from("indirect calls:");
        let mut any = false;
        for (k, name) in Kind::NAMES.iter().enumerate() {
            let mut routes = String::new();
            for r in Route::ALL {
                let n = self.0[k][r as usize].load(Relaxed);
                if n != 0 {
                    routes.push_str(&format!(" {}={n}", r.name()));
                }
            }
            if !routes.is_empty() {
                out.push_str(&format!("{} {name}{routes}", if any { ";" } else { "" }));
                any = true;
            }
        }
        any.then_some(out)
    }
}

/// The process's indirect calls: logged beside the `VMMATE_D3D_PROFILE` line and at device
/// release.
pub static COUNTS: Counts = Counts::new();

/// Counts one indirect call in [`COUNTS`].
pub fn count(kind: Kind, route: Route) {
    COUNTS.add(kind, route);
}

/// Why a call's arguments are refused (the call then draws nothing, as D3D11's runtime drops
/// such a call; its debug layer reports it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// No argument buffer.
    NoBuffer,
    /// AlignedByteOffsetForArgs is not a multiple of 4.
    Unaligned,
    /// The arguments do not lie inside the buffer.
    OutOfRange,
}

/// The byte range `offset..offset + len` of a `width`-byte argument buffer, checked.
pub fn range(offset: u32, len: u32, width: u32) -> Result<std::ops::Range<usize>, Refused> {
    if !offset.is_multiple_of(4) {
        return Err(Refused::Unaligned);
    }
    let end = offset.checked_add(len).ok_or(Refused::OutOfRange)?;
    if end > width {
        return Err(Refused::OutOfRange);
    }
    Ok(offset as usize..end as usize)
}

/// DrawInstanced's and DrawIndexedInstanced's arguments, and their one emptiness rule
/// (`is_empty`: an empty draw is skipped), shared with the executor, which skips compiling a
/// pipeline for an empty GPU-route draw by the same rule (vmmate-gpu `exec/indirect.rs`).
pub use vmmate_gpucmd::indirect::{Draw, DrawIndexed};

#[cfg(test)]
mod tests {
    use super::*;

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn switch_values() {
        for default in [false, true] {
            assert!(switch_on(Some("1"), default));
            assert!(switch_on(Some("2"), default));
            assert!(!switch_on(Some("0"), default));
            assert_eq!(switch_on(None, default), default);
            for v in ["", "off", "false", "yes", "00", "12"] {
                assert_eq!(switch_on(Some(v), default), default, "{v:?} is ignored");
            }
        }
    }

    /// GI1's flip: unset is on, `=0` (the kill switch) is off, and a value the controller would
    /// not forward (`off`) leaves it on, as it arrives through the controller.
    #[test]
    fn unset_is_on_and_zero_kills_it() {
        const { assert!(DEFAULT_ON) };
        assert!(switch_on(None, DEFAULT_ON));
        assert!(!switch_on(Some("0"), DEFAULT_ON));
        assert!(switch_on(Some("off"), DEFAULT_ON));
    }

    #[test]
    fn fallback_causes_index_their_counters() {
        for (i, f) in Fallback::ALL.iter().enumerate() {
            assert_eq!(*f as usize, i);
            assert!(!f.name().is_empty());
        }
    }

    #[test]
    fn counts_line_lists_non_zero_routes_per_kind() {
        let c = Counts::new();
        assert_eq!(c.line(), None, "no indirect call: no line");
        for _ in 0..3 {
            c.add(Kind::Dispatch, Route::Gpu);
        }
        c.add(Kind::DrawIndexed, Route::ReadbackOff);
        c.add(Kind::DrawIndexed, Route::ReadbackOff);
        c.add(Kind::DrawIndexed, Route::FailRescued);
        assert_eq!(c.get(Kind::Dispatch, Route::Gpu), 3);
        assert_eq!(
            c.line().as_deref(),
            Some("indirect calls: dispatch gpu=3; draw_indexed rb_switch_off=2 fail_rescued=1")
        );
    }

    #[test]
    fn routes_index_their_counters_and_map_every_cause() {
        for (i, r) in Route::ALL.iter().enumerate() {
            assert_eq!(*r as usize, i);
            assert!(!r.name().is_empty());
        }
        assert_eq!(Route::readback(Fallback::Consumer), Route::ReadbackConsumer);
        assert_eq!(
            Route::readback(Fallback::StreamOutput),
            Route::ReadbackStreamOutput
        );
        assert_eq!(Route::failed(ReadbackFailure::Chunk), Route::FailChunk);
        assert_eq!(Route::failed(ReadbackFailure::Rescued), Route::FailRescued);
        assert_eq!(Route::failed(ReadbackFailure::Broken), Route::FailBroken);
        for f in Fallback::ALL {
            assert_eq!(Route::failed(ReadbackFailure::Lost(f)), Route::FailDropped);
        }
        assert_eq!(
            Route::failed(ReadbackFailure::RescueOff),
            Route::FailDropped
        );
        assert!(rescue_on(None) && rescue_on(Some("1")) && rescue_on(Some("")));
        assert!(!rescue_on(Some("0")));
        assert_eq!(Kind::Dispatch.args_len(), 12);
        assert_eq!(Kind::Draw.args_len(), 16);
        assert_eq!(Kind::DrawIndexed.args_len(), 20);
    }

    /// App-controlled offsets and buffer widths against a model in 64-bit arithmetic (no
    /// wrap): `range` accepts exactly the 4-aligned ranges inside the buffer, and the parsed
    /// arguments are the buffer's words at that offset, whatever the width (i686 included).
    #[test]
    fn ranges_and_arguments_match_a_wide_model() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let edge = [
            0,
            1,
            2,
            3,
            4,
            11,
            12,
            16,
            19,
            20,
            21,
            4095,
            u32::MAX - 20,
            u32::MAX - 3,
            u32::MAX,
        ];
        for i in 0..200_000 {
            let pick = |v: u64| -> u32 {
                if v.is_multiple_of(4) {
                    edge[(v / 4 % edge.len() as u64) as usize]
                } else {
                    (v >> 8) as u32 % 256
                }
            };
            let (offset, width) = (pick(next()), pick(next()));
            let len = [DRAW_LEN, DRAW_INDEXED_LEN, DISPATCH_LEN][i % 3];
            let want = if !offset.is_multiple_of(4) {
                Err(Refused::Unaligned)
            } else if u64::from(offset) + u64::from(len) > u64::from(width) {
                Err(Refused::OutOfRange)
            } else {
                Ok(offset as usize..offset as usize + len as usize)
            };
            assert_eq!(
                range(offset, len, width),
                want,
                "offset {offset} len {len} width {width}"
            );
            if let (Ok(r), true) = (want, width <= 256) {
                let buf: Vec<u8> = (0..width).map(|b| (b as u8).wrapping_mul(37)).collect();
                let w = |k: usize| {
                    u32::from_le_bytes(
                        buf[r.start + 4 * k..r.start + 4 * k + 4]
                            .try_into()
                            .unwrap(),
                    )
                };
                if len == DRAW_LEN {
                    let d = Draw::parse(&buf[r.clone()]).unwrap();
                    assert_eq!(
                        (d.vertices, d.instances, d.start_vertex, d.start_instance),
                        (w(0), w(1), w(2), w(3))
                    );
                } else if len == DRAW_INDEXED_LEN {
                    let d = DrawIndexed::parse(&buf[r.clone()]).unwrap();
                    assert_eq!(
                        (
                            d.indices,
                            d.instances,
                            d.start_index,
                            d.base_vertex,
                            d.start_instance
                        ),
                        (w(0), w(1), w(2), w(3) as i32, w(4))
                    );
                }
            }
        }
    }

    #[test]
    fn ranges_are_aligned_and_inside_the_buffer() {
        assert_eq!(range(0, DRAW_LEN, 16), Ok(0..16));
        assert_eq!(range(4, DRAW_INDEXED_LEN, 24), Ok(4..24));
        assert_eq!(range(2, DRAW_LEN, 64), Err(Refused::Unaligned));
        assert_eq!(range(8, DRAW_LEN, 20), Err(Refused::OutOfRange));
        assert_eq!(
            range(u32::MAX - 3, DRAW_LEN, u32::MAX),
            Err(Refused::OutOfRange),
            "wrap"
        );
        assert_eq!(range(0, DISPATCH_LEN, 11), Err(Refused::OutOfRange));
        assert_eq!(range(0, DISPATCH_LEN, 12), Ok(0..12));
    }

    #[test]
    fn draw_arguments_in_d3d11_order() {
        let d = Draw::parse(&words(&[36, 2, 6, 5])).unwrap();
        assert_eq!(
            d,
            Draw {
                vertices: 36,
                instances: 2,
                start_vertex: 6,
                start_instance: 5
            }
        );
        assert!(!d.is_empty());
        assert!(Draw::parse(&words(&[3, 0, 0, 0])).unwrap().is_empty());
        assert!(Draw::parse(&words(&[0, 9, 0, 0])).unwrap().is_empty());
        assert_eq!(Draw::parse(&words(&[1, 2, 3])), None, "short");
    }

    #[test]
    fn indexed_draw_arguments_with_a_negative_base_vertex() {
        let d = DrawIndexed::parse(&words(&[12, 3, 100, (-4i32) as u32, 7])).unwrap();
        assert_eq!(
            d,
            DrawIndexed {
                indices: 12,
                instances: 3,
                start_index: 100,
                base_vertex: -4,
                start_instance: 7
            }
        );
        assert!(
            DrawIndexed::parse(&words(&[0, 1, 0, 0, 0]))
                .unwrap()
                .is_empty()
        );
        assert_eq!(DrawIndexed::parse(&words(&[1, 2, 3, 4])), None, "short");
        // the bytes a buffer holds at an offset: the range, then the parse
        let mut buf = vec![0xee; 4];
        buf.extend(words(&[6, 1, 0, 2, 0]));
        let r = range(4, DRAW_INDEXED_LEN, buf.len() as u32).unwrap();
        assert_eq!(DrawIndexed::parse(&buf[r]).unwrap().base_vertex, 2);
    }
}
