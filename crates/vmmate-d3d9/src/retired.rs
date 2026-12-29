//! Direct3D 7 retired texture render states, the Get answers of the stage states that section I
//! converts, and what Direct3D 7 state blocks record, capture and apply for them.
//!
//! Written from docs/specs/d3d9-tables.md section J, rules LR-1 to LR-14 and
//! tests LR-T1 to LR-T23, on top of section I ([`crate::tss`]: TS-1 to TS-5, ZB-1 to ZB-3).
//! Everything about a retired state is our own choice (LR-2): a program that never uses one sees
//! exactly section I.
//!
//! # API
//!
//! One [`State`] per Direct3D 7 device, created with [`State::new`]`(unit)`, where `unit` is ZB-2's
//! depth units per z-bias unit (NEEDS-SOURCE, so the caller passes the value it keeps). It holds,
//! in Direct3D 7's numbering and enumeration, the value every Get of these states answers from:
//!
//! - the stage states TS-1 and TS-2 convert ([`d3dtss::ADDRESS`] to [`d3dtss::MAXANISOTROPY`], 12
//!   to 21) on stages 0 to 7, each with its own value (TS-2: ADDRESS too), starting at Microsoft's
//!   defaults ([`DEFAULTS`], LR-7);
//! - ZBIAS (ZB-3, LR-9), starting at 0;
//! - the remembered-only retired states of LR-5, starting at 0.
//!
//! Each Set and each apply hands the caller, through the `out` callback, the writes it makes on
//! its Direct3D 9 device, already converted by TS-1, TS-2, TS-4 and ZB-1: [`Write::Sampler`] for a
//! D3D9 sampler state and [`Write::RenderState`] for `D3DRS_DEPTHBIAS`. The caller never converts
//! back: every Get of these states is answered here (TS-5, LR-7, LR-9).
//!
//! - [`State::set_render_state`]`(state, value, out)` and [`State::get_render_state`]`(state)`
//!   take a Direct3D 7 render state. `None`: not a state of this module (only ZBIAS and LR-1's
//!   retired states are), so the caller answers as before (LR-14: WRAP0 and every other render
//!   state). `Some(Err(e))` is the HRESULT [`Error::hresult`] gives, here [`Error::InvalidParams`]
//!   (`DDERR_INVALIDPARAMS` (LR-4's bad filter values, LR-6's refused states) and changes nothing;
//!   `Some(Ok(..))` is `D3D_OK`. A retired state of LR-3 is exactly its stage-0 alias's Set and Get.
//! - [`State::set_stage_state`]`(stage, state, value, out)` and
//!   [`State::get_stage_state`]`(stage, state)` take a Direct3D 7 texture stage state. `None` when
//!   `state` is not 12 to 21 or `stage` is above 7: the caller keeps its own answer for those
//!   (LR-14). A
//!   Set of these states always succeeds.
//! - [`State::begin_block`] and [`State::end_block`] bracket a recording. While it runs, a Set of
//!   a converted stage state (directly or through a retired alias) or of ZBIAS is held in the block
//!   being recorded, with the value written, and changes neither the device nor a Get (LR-10). The
//!   LR-5 states are stored at once, as outside a recording. A second `begin_block` returns
//!   [`Error::InBeginStateBlock`], an `end_block` without one [`Error::NotInBeginStateBlock`], and
//!   neither changes anything (LR-13).
//! - [`State::create_block`]`(kind)`, [`State::capture_block`] and [`State::apply_block`] are
//!   `CreateStateBlock`, `CaptureStateBlock` and `ApplyStateBlock` (LR-11, LR-12). [`Kind::All`]
//!   and [`Kind::Pixel`] hold every converted stage state of every stage and ZBIAS;
//!   [`Kind::Vertex`] holds none of them (Pixel and Vertex retained until WP-25 step J2). Capture
//!   replaces each held value with the current Get answer and adds no state. Apply sets each held
//!   value as a Set outside a recording would. While a recording runs both return
//!   [`Error::InBeginStateBlock`] and change nothing, not even the recording (LR-13a, as SB-10
//!   says for Direct3D 9). They take the block the caller's handle names; `None` (a handle that
//!   names no block) gives [`Error::InvalidStateBlock`] outside a recording; while one runs the
//!   recording is checked first (LR-13a, LR-T22). [`State::recording`] answers whether a
//!   recording is open, for the caller's `CreateStateBlock` and `DeleteStateBlock`, which are
//!   refused while it is (LR-13b, LR-T23). A [`Block`] is a plain value the
//!   caller keeps beside its own Direct3D 9 state block, so `DeleteStateBlock` is the caller's
//!   (dropping it). LR-5 states are never in a block.
//!
//! No call allocates or locks.

use crate::tss::{self, Face, Target, ZBias, d3dtss};

/// A refused call; the caller returns [`Error::hresult`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// `DDERR_INVALIDPARAMS`: LR-4's bad filter values, LR-6's refused states.
    InvalidParams,
    /// `D3DERR_INBEGINSTATEBLOCK` (2101): a Begin, Capture or Apply while a block records (LR-13,
    /// LR-13a).
    InBeginStateBlock,
    /// `D3DERR_NOTINBEGINSTATEBLOCK` (2102): an End with no recording (LR-13).
    NotInBeginStateBlock,
    /// `D3DERR_INVALIDSTATEBLOCK` (2100): a handle that names no block, outside a recording
    /// (LR-13a).
    InvalidStateBlock,
}

impl Error {
    /// The HRESULT: `E_INVALIDARG` for `DDERR_INVALIDPARAMS`, and DirectX 7's `d3d.h` errors as
    /// `MAKE_DDHRESULT(n)` (0x8876_0000 | n).
    pub fn hresult(self) -> u32 {
        match self {
            Error::InvalidParams => 0x8007_0057,
            Error::InvalidStateBlock => 0x8876_0000 | 2100,
            Error::InBeginStateBlock => 0x8876_0000 | 2101,
            Error::NotInBeginStateBlock => 0x8876_0000 | 2102,
        }
    }
}

/// A write the caller makes on its Direct3D 9 device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    /// `SetSamplerState(sampler, state, value)`.
    Sampler {
        sampler: u32,
        state: u32,
        value: u32,
    },
    /// `SetRenderState(state, value)`: [`tss::DEPTHBIAS`] for ZBIAS (ZB-1).
    RenderState { state: u32, value: u32 },
}

/// Direct3D 7 render states this module answers (LR-1, ZB-1).
pub mod d3drs {
    pub const TEXTUREHANDLE: u32 = 1;
    pub const TEXTUREADDRESS: u32 = 3;
    pub const WRAPU: u32 = 5;
    pub const WRAPV: u32 = 6;
    pub const MONOENABLE: u32 = 11;
    pub const ROP2: u32 = 12;
    pub const PLANEMASK: u32 = 13;
    pub const TEXTUREMAG: u32 = 17;
    pub const TEXTUREMIN: u32 = 18;
    pub const TEXTUREMAPBLEND: u32 = 21;
    pub const SUBPIXEL: u32 = 31;
    pub const SUBPIXELX: u32 = 32;
    pub const STIPPLEENABLE: u32 = 39;
    pub const BORDERCOLOR: u32 = 43;
    pub const TEXTUREADDRESSU: u32 = 44;
    pub const TEXTUREADDRESSV: u32 = 45;
    pub const MIPMAPLODBIAS: u32 = 46;
    pub const ZBIAS: u32 = crate::tss::ZBIAS;
    pub const ANISOTROPY: u32 = 49;
    pub const FLUSHBATCH: u32 = 50;
    pub const TRANSLUCENTSORTINDEPENDENT: u32 = 51;
    pub const STIPPLEPATTERN00: u32 = 64;
    pub const STIPPLEPATTERN31: u32 = 95;
}

/// LR-4's table: `D3DTEXTUREFILTER` 1 to 6 as (MAGFILTER `D3DTFG_`, MINFILTER `D3DTFN_`,
/// MIPFILTER `D3DTFP_`).
pub const TEXTUREFILTER: [(u32, u32, u32); 6] = [
    (1, 1, 1),
    (2, 2, 1),
    (1, 1, 2),
    (2, 2, 2),
    (1, 1, 3),
    (2, 2, 3),
];

/// The first converted stage state; slot `i` of a stage holds state `FIRST + i` (TS-2: ADDRESS
/// keeps its own value for its Get).
const FIRST: u32 = d3dtss::ADDRESS;
const SLOTS: usize = (d3dtss::MAXANISOTROPY - FIRST + 1) as usize;
const STAGES: usize = 8;

/// LR-7's defaults of stage states 12 to 21 (ADDRESS, ADDRESSU, ADDRESSV, BORDERCOLOR, MAGFILTER,
/// MINFILTER, MIPFILTER, MIPMAPLODBIAS, MAXMIPLEVEL, MAXANISOTROPY).
pub const DEFAULTS: [u32; SLOTS] = [1, 1, 1, 0, 1, 1, 1, 0, 0, 1];

/// LR-5's remembered-only states other than the stipple patterns, in storage order.
const KEPT: [u32; 10] = [
    d3drs::WRAPU,
    d3drs::WRAPV,
    d3drs::MONOENABLE,
    d3drs::ROP2,
    d3drs::PLANEMASK,
    d3drs::SUBPIXEL,
    d3drs::SUBPIXELX,
    d3drs::STIPPLEENABLE,
    d3drs::FLUSHBATCH,
    d3drs::TRANSLUCENTSORTINDEPENDENT,
];
const PATTERNS: usize = (d3drs::STIPPLEPATTERN31 - d3drs::STIPPLEPATTERN00 + 1) as usize;

/// The slot of stage state `state` (12 to 21).
fn slot(state: u32) -> Option<usize> {
    (FIRST..=d3dtss::MAXANISOTROPY)
        .contains(&state)
        .then(|| (state - FIRST) as usize)
}

fn kept_index(state: u32) -> Option<usize> {
    if (d3drs::STIPPLEPATTERN00..=d3drs::STIPPLEPATTERN31).contains(&state) {
        return Some(KEPT.len() + (state - d3drs::STIPPLEPATTERN00) as usize);
    }
    KEPT.iter().position(|&s| s == state)
}

/// LR-3: the stage-0 stage state a retired state other than TEXTUREMAG and TEXTUREMIN aliases,
/// with the value unchanged.
fn alias(state: u32) -> Option<u32> {
    Some(match state {
        d3drs::TEXTUREADDRESS => d3dtss::ADDRESS,
        d3drs::BORDERCOLOR => d3dtss::BORDERCOLOR,
        d3drs::TEXTUREADDRESSU => d3dtss::ADDRESSU,
        d3drs::TEXTUREADDRESSV => d3dtss::ADDRESSV,
        d3drs::MIPMAPLODBIAS => d3dtss::MIPMAPLODBIAS,
        d3drs::ANISOTROPY => d3dtss::MAXANISOTROPY,
        _ => return None,
    })
}

/// Which states a created block holds (`D3DSTATEBLOCKTYPE`, LR-11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    All,
    Pixel,
    Vertex,
}

impl Kind {
    /// `D3DSBT_ALL` (1), `D3DSBT_PIXELSTATE` (2), `D3DSBT_VERTEXSTATE` (3); None otherwise.
    pub fn from_d3d(value: u32) -> Option<Kind> {
        match value {
            1 => Some(Kind::All),
            2 => Some(Kind::Pixel),
            3 => Some(Kind::Vertex),
            _ => None,
        }
    }
}

/// The states of this module that one Direct3D 7 state block holds, with their Direct3D 7 values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Block {
    stages: [[Option<u32>; SLOTS]; STAGES],
    zbias: Option<u32>,
}

/// One Direct3D 7 device's state for this module (see the module doc).
#[derive(Clone, Debug)]
pub struct State {
    unit: f32,
    stages: [[u32; SLOTS]; STAGES],
    zbias: ZBias,
    kept: [u32; KEPT.len() + PATTERNS],
    recording: Option<Block>,
}

impl State {
    /// A newly created device: LR-7's defaults, ZBIAS 0, the LR-5 states 0, no recording.
    pub fn new(unit: f32) -> State {
        State {
            unit,
            stages: [DEFAULTS; STAGES],
            zbias: ZBias::default(),
            kept: [0; KEPT.len() + PATTERNS],
            recording: None,
        }
    }

    /// `SetRenderState(state, value)` of ZBIAS or a retired state (LR-3 to LR-6, LR-9, LR-10).
    pub fn set_render_state(
        &mut self,
        state: u32,
        value: u32,
        mut out: impl FnMut(Write),
    ) -> Option<Result<(), Error>> {
        if let Some(i) = kept_index(state) {
            self.kept[i] = value;
            return Some(Ok(()));
        }
        match state {
            d3drs::TEXTUREHANDLE | d3drs::TEXTUREMAPBLEND => {
                return Some(Err(Error::InvalidParams));
            }
            d3drs::ZBIAS => match &mut self.recording {
                Some(block) => block.zbias = Some(value),
                None => self.write_zbias(value, &mut out),
            },
            d3drs::TEXTUREMAG | d3drs::TEXTUREMIN => {
                let Some(&(mag, min, mip)) = value
                    .checked_sub(1)
                    .and_then(|i| TEXTUREFILTER.get(i as usize))
                else {
                    return Some(Err(Error::InvalidParams));
                };
                if state == d3drs::TEXTUREMAG {
                    self.set(0, d3dtss::MAGFILTER, mag, &mut out);
                } else {
                    self.set(0, d3dtss::MINFILTER, min, &mut out);
                    self.set(0, d3dtss::MIPFILTER, mip, &mut out);
                }
            }
            _ => self.set(0, alias(state)?, value, &mut out),
        }
        Some(Ok(()))
    }

    /// `GetRenderState(state)` of ZBIAS or a retired state (LR-5, LR-6, LR-8, LR-9).
    pub fn get_render_state(&self, state: u32) -> Option<Result<u32, Error>> {
        if let Some(i) = kept_index(state) {
            return Some(Ok(self.kept[i]));
        }
        let stage0 = |s: u32| self.stages[0][(s - FIRST) as usize];
        Some(Ok(match state {
            d3drs::TEXTUREHANDLE | d3drs::TEXTUREMAPBLEND => {
                return Some(Err(Error::InvalidParams));
            }
            d3drs::ZBIAS => self.zbias.get(),
            d3drs::TEXTUREMAG if stage0(d3dtss::MAGFILTER) == 1 => 1,
            d3drs::TEXTUREMAG => 2,
            d3drs::TEXTUREMIN => {
                let mip_row = match stage0(d3dtss::MIPFILTER) {
                    2 => 3,
                    3 => 5,
                    _ => 1,
                };
                mip_row + u32::from(stage0(d3dtss::MINFILTER) != 1)
            }
            _ => self.get_stage_state(0, alias(state)?)?,
        }))
    }

    /// `SetTextureStageState(stage, state, value)` of a stage state TS-1 or TS-2 converts (LR-7,
    /// LR-10).
    pub fn set_stage_state(
        &mut self,
        stage: u32,
        state: u32,
        value: u32,
        mut out: impl FnMut(Write),
    ) -> Option<()> {
        if stage as usize >= STAGES || slot(state).is_none() {
            return None;
        }
        self.set(stage as usize, state, value, &mut out);
        Some(())
    }

    /// `GetTextureStageState(stage, state)` of a stage state TS-1 or TS-2 converts: the value of
    /// the last write (LR-7); ADDRESS returns its own value, and ADDRESSU and ADDRESSV theirs (TS-2).
    pub fn get_stage_state(&self, stage: u32, state: u32) -> Option<u32> {
        let slot = slot(state)?;
        Some(self.stages.get(stage as usize)?[slot])
    }

    /// `BeginStateBlock` (LR-10).
    pub fn begin_block(&mut self) -> Result<(), Error> {
        if self.recording.is_some() {
            return Err(Error::InBeginStateBlock);
        }
        self.recording = Some(Block::default());
        Ok(())
    }

    /// Whether a recording is open: a [`State::begin_block`] succeeded and its
    /// [`State::end_block`] has not come yet. The query changes nothing. The caller refuses
    /// `CreateStateBlock` and `DeleteStateBlock` with [`Error::InBeginStateBlock`] while it
    /// answers yes, before it looks at the type or the handle (LR-13b).
    pub fn recording(&self) -> bool {
        self.recording.is_some()
    }

    /// `EndStateBlock`: the block recorded since [`State::begin_block`].
    pub fn end_block(&mut self) -> Result<Block, Error> {
        self.recording.take().ok_or(Error::NotInBeginStateBlock)
    }

    /// `CreateStateBlock(kind)` (LR-11).
    pub fn create_block(&self, kind: Kind) -> Block {
        if kind == Kind::Vertex {
            return Block::default();
        }
        Block {
            stages: self.stages.map(|stage| stage.map(Some)),
            zbias: Some(self.zbias.get()),
        }
    }

    /// `CaptureStateBlock` (LR-11) of the block the caller's handle names (None: it names none).
    /// Refused while a recording runs (LR-13a).
    pub fn capture_block(&self, block: Option<&mut Block>) -> Result<(), Error> {
        if self.recording.is_some() {
            return Err(Error::InBeginStateBlock);
        }
        let block = block.ok_or(Error::InvalidStateBlock)?;
        for (held, now) in block.stages.iter_mut().zip(&self.stages) {
            for (h, &v) in held.iter_mut().zip(now) {
                if h.is_some() {
                    *h = Some(v);
                }
            }
        }
        if block.zbias.is_some() {
            block.zbias = Some(self.zbias.get());
        }
        Ok(())
    }

    /// `ApplyStateBlock` (LR-12) of the block the caller's handle names (None: it names none).
    /// Refused while a recording runs (LR-13a).
    pub fn apply_block(
        &mut self,
        block: Option<&Block>,
        mut out: impl FnMut(Write),
    ) -> Result<(), Error> {
        if self.recording.is_some() {
            return Err(Error::InBeginStateBlock);
        }
        let block = block.ok_or(Error::InvalidStateBlock)?;
        for (stage, held) in block.stages.iter().enumerate() {
            for (slot, v) in held.iter().enumerate() {
                if let Some(v) = *v {
                    self.write(stage, slot, v, &mut out);
                }
            }
        }
        if let Some(n) = block.zbias {
            self.write_zbias(n, &mut out);
        }
        Ok(())
    }

    fn set(&mut self, stage: usize, state: u32, value: u32, out: &mut impl FnMut(Write)) {
        let Some(slot) = slot(state) else {
            return;
        };
        match &mut self.recording {
            Some(block) => block.stages[stage][slot] = Some(value),
            None => self.write(stage, slot, value, out),
        }
    }

    /// A write of slot `slot`: its Get's value, and the device's sampler states. ADDRESS sets
    /// both address states of the device and neither Get of them (TS-2, LR-7).
    fn write(&mut self, stage: usize, slot: usize, value: u32, out: &mut impl FnMut(Write)) {
        self.stages[stage][slot] = value;
        let states: &[u32] = match tss::stage_state(Face::D3D7, stage as u32, FIRST + slot as u32) {
            Some(Target::Sampler { state, .. }) => &[state],
            Some(Target::AddressUv { .. }) => &[tss::samp::ADDRESSU, tss::samp::ADDRESSV],
            _ => &[],
        };
        for &state in states {
            out(Write::Sampler {
                sampler: stage as u32,
                state,
                value: tss::sampler_value(Face::D3D7, state, value),
            });
        }
    }

    fn write_zbias(&mut self, n: u32, out: &mut impl FnMut(Write)) {
        let value = self.zbias.set(n, self.unit);
        out(Write::RenderState {
            state: tss::DEPTHBIAS,
            value,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::d3drs::*;
    use super::*;
    use crate::tss::{filter, samp};

    const ADDRESS: u32 = d3dtss::ADDRESS;
    const ADDRESSU: u32 = d3dtss::ADDRESSU;
    const ADDRESSV: u32 = d3dtss::ADDRESSV;
    const MAG: u32 = d3dtss::MAGFILTER;
    const MIN: u32 = d3dtss::MINFILTER;
    const MIP: u32 = d3dtss::MIPFILTER;
    const TFG_POINT: u32 = 1;
    const TFG_LINEAR: u32 = 2;
    const TFG_FLATCUBIC: u32 = 3;
    const TFG_GAUSSIANCUBIC: u32 = 4;
    const TFN_POINT: u32 = 1;
    const TFN_ANISOTROPIC: u32 = 3;
    const TFP_NONE: u32 = 1;
    const TFP_LINEAR: u32 = 3;
    const WRAP: u32 = 1;
    const MIRROR: u32 = 2;
    const CLAMP: u32 = 3;
    const BORDER: u32 = 4;
    const STIPPLEPATTERN07: u32 = STIPPLEPATTERN00 + 7;
    const WRAP0: u32 = 128;
    const UNIT: f32 = 0.25;

    /// One step of an LR-T row. A Set or Get expects `D3D_OK` unless it says Bad.
    #[derive(Clone, Copy, Debug)]
    enum C {
        Rs(u32, u32),
        RsBad(u32, u32),
        Ts(u32, u32, u32),
        GetRs(u32, u32),
        GetRsBad(u32),
        GetTs(u32, u32, u32),
        /// The render state is the caller's: this module neither answers nor writes it.
        NotOurs(u32),
        /// CreateStateBlock into block slot 0 ("b").
        Create(Kind),
        /// Capture and Apply of slot 0.
        Capture,
        Apply,
        /// Apply of slot n.
        ApplySlot(usize),
        /// Capture and Apply of slot 0 refused with this error: the block, the device and the
        /// recording stay as they were.
        CaptureErr(Error),
        ApplyErr(Error),
        /// Capture and Apply of a handle that names no block.
        CaptureNone,
        ApplyNone,
        Begin,
        BeginErr(Error),
        /// EndStateBlock into slot 0, or into slot n ("r").
        End,
        EndInto(usize),
        EndErr(Error),
        /// DeleteStateBlock of slot n: the caller drops the block, so its handle names none.
        Delete(usize),
        /// The D3D9 device's sampler state, as the writes left it.
        Sampler(u32, u32, u32),
        /// The D3D9 device's DEPTHBIAS is ZB-1's for this ZBIAS.
        DepthBias(u32),
        /// Writes handed to the D3D9 device so far.
        Writes(usize),
    }
    use C::*;

    #[derive(Default)]
    struct Device {
        samplers: [[Option<u32>; 14]; 8],
        depth_bias: Option<u32>,
        writes: usize,
    }

    impl Device {
        fn take(&mut self, w: Write) {
            self.writes += 1;
            match w {
                Write::Sampler {
                    sampler,
                    state,
                    value,
                } => self.samplers[sampler as usize][state as usize] = Some(value),
                Write::RenderState { state, value } => {
                    assert_eq!(state, tss::DEPTHBIAS);
                    self.depth_bias = Some(value);
                }
            }
        }
    }

    fn run(name: &str, calls: &[C]) {
        let mut s = State::new(UNIT);
        let mut dev = Device::default();
        let mut blocks: [Option<Block>; 2] = [None, None];
        for (i, &c) in calls.iter().enumerate() {
            let at = format!("{name} step {i}: {c:?}");
            match c {
                Rs(st, v) => {
                    assert_eq!(
                        s.set_render_state(st, v, |w| dev.take(w)),
                        Some(Ok(())),
                        "{at}"
                    )
                }
                RsBad(st, v) => assert_eq!(
                    s.set_render_state(st, v, |w| dev.take(w)),
                    Some(Err(Error::InvalidParams)),
                    "{at}"
                ),
                Ts(st_stage, st, v) => assert_eq!(
                    s.set_stage_state(st_stage, st, v, |w| dev.take(w)),
                    Some(()),
                    "{at}"
                ),
                GetRs(st, v) => assert_eq!(s.get_render_state(st), Some(Ok(v)), "{at}"),
                GetRsBad(st) => {
                    assert_eq!(
                        s.get_render_state(st),
                        Some(Err(Error::InvalidParams)),
                        "{at}"
                    )
                }
                GetTs(stage, st, v) => assert_eq!(s.get_stage_state(stage, st), Some(v), "{at}"),
                NotOurs(st) => {
                    let before = dev.writes;
                    assert_eq!(s.get_render_state(st), None, "{at}");
                    assert_eq!(s.set_render_state(st, 1, |w| dev.take(w)), None, "{at}");
                    assert_eq!(dev.writes, before, "{at}");
                }
                Create(kind) => blocks[0] = Some(s.create_block(kind)),
                Capture => s.capture_block(blocks[0].as_mut()).expect(&at),
                Apply => s
                    .apply_block(blocks[0].as_ref(), |w| dev.take(w))
                    .expect(&at),
                ApplySlot(n) => s
                    .apply_block(blocks[n].as_ref(), |w| dev.take(w))
                    .expect(&at),
                CaptureErr(e) => {
                    let before = blocks[0];
                    assert_eq!(s.capture_block(blocks[0].as_mut()), Err(e), "{at}");
                    assert_eq!(blocks[0], before, "{at}");
                }
                ApplyErr(e) => {
                    let before = dev.writes;
                    assert_eq!(
                        s.apply_block(blocks[0].as_ref(), |w| dev.take(w)),
                        Err(e),
                        "{at}"
                    );
                    assert_eq!(dev.writes, before, "{at}");
                }
                CaptureNone => {
                    assert_eq!(s.capture_block(None), Err(Error::InvalidStateBlock), "{at}")
                }
                ApplyNone => {
                    let before = dev.writes;
                    assert_eq!(
                        s.apply_block(None, |w| dev.take(w)),
                        Err(Error::InvalidStateBlock),
                        "{at}"
                    );
                    assert_eq!(dev.writes, before, "{at}");
                }
                Begin => s.begin_block().expect(&at),
                BeginErr(e) => assert_eq!(s.begin_block(), Err(e), "{at}"),
                End => blocks[0] = Some(s.end_block().expect(&at)),
                EndInto(n) => blocks[n] = Some(s.end_block().expect(&at)),
                EndErr(e) => assert_eq!(s.end_block().map(|_| ()), Err(e), "{at}"),
                Delete(n) => blocks[n] = None,
                Sampler(sampler, st, v) => {
                    assert_eq!(dev.samplers[sampler as usize][st as usize], Some(v), "{at}")
                }
                DepthBias(n) => assert_eq!(
                    dev.depth_bias,
                    Some(tss::depth_bias(n, UNIT).to_bits()),
                    "{at}"
                ),
                Writes(n) => assert_eq!(dev.writes, n, "{at}"),
            }
        }
    }

    /// Section J.4's answer table, one entry per row. Loops of a row are unrolled here.
    fn rows() -> Vec<(&'static str, Vec<C>)> {
        let lr_t5 = (1..=6u32)
            .flat_map(|v| {
                let (_, min, mip) = TEXTUREFILTER[v as usize - 1];
                [
                    Rs(TEXTUREMIN, v),
                    GetTs(0, MIN, min),
                    GetTs(0, MIP, mip),
                    GetRs(TEXTUREMIN, v),
                    Sampler(0, samp::MINFILTER, min),
                    Sampler(0, samp::MIPFILTER, mip - 1),
                ]
            })
            .collect();
        let lr_t6 = (3..=6u32)
            .flat_map(|v| {
                let (mag, _, _) = TEXTUREFILTER[v as usize - 1];
                [
                    Rs(TEXTUREMAG, v),
                    GetTs(0, MAG, mag),
                    GetRs(TEXTUREMAG, if v % 2 == 1 { 1 } else { 2 }),
                    Sampler(0, samp::MAGFILTER, mag),
                ]
            })
            .collect();
        let mut lr_t13 = vec![Ts(0, MAG, TFG_FLATCUBIC), Rs(ZBIAS, 3)];
        for (kind, held) in [
            (Kind::All, true),
            (Kind::Pixel, true),
            (Kind::Vertex, false),
        ] {
            let (mag, z) = if held {
                (TFG_FLATCUBIC, 3)
            } else {
                (TFG_POINT, 7)
            };
            lr_t13.extend([
                Create(kind),
                Ts(0, MAG, TFG_POINT),
                Rs(ZBIAS, 7),
                Apply,
                GetTs(0, MAG, mag),
                GetRs(ZBIAS, z),
                DepthBias(z),
                Ts(0, MAG, TFG_FLATCUBIC),
                Rs(ZBIAS, 3),
            ]);
        }
        let lr_t14_gets =
            |min, z, mag| [GetTs(2, MIN, min), GetRs(ZBIAS, z), GetRs(TEXTUREMAG, mag)];
        let mut lr_t14 = vec![Ts(2, MIN, TFN_ANISOTROPIC), Rs(ZBIAS, 4), Begin];
        lr_t14.extend([
            Ts(2, MIN, TFN_POINT),
            Rs(ZBIAS, 9),
            Rs(TEXTUREMAG, 2),
            Writes(2),
        ]);
        lr_t14.extend(lr_t14_gets(TFN_ANISOTROPIC, 4, 1));
        lr_t14.extend([
            Sampler(2, samp::MINFILTER, filter::ANISOTROPIC),
            DepthBias(4),
            End,
        ]);
        lr_t14.extend(lr_t14_gets(TFN_ANISOTROPIC, 4, 1));
        lr_t14.push(Apply);
        lr_t14.extend(lr_t14_gets(TFN_POINT, 9, 2));
        lr_t14.extend([
            Sampler(2, samp::MINFILTER, filter::POINT),
            Sampler(0, samp::MAGFILTER, filter::LINEAR),
            DepthBias(9),
        ]);

        vec![
            (
                "LR-T1",
                vec![
                    GetRs(TEXTUREMAG, 1),
                    GetRs(TEXTUREMIN, 1),
                    GetRs(TEXTUREADDRESS, 1),
                    GetRs(ANISOTROPY, 1),
                    GetRs(ZBIAS, 0),
                    GetTs(0, MAG, TFG_POINT),
                    GetTs(0, MIP, TFP_NONE),
                ],
            ),
            (
                "LR-T2",
                vec![
                    Ts(0, MAG, TFG_POINT),
                    Rs(TEXTUREMAG, 2),
                    GetTs(0, MAG, TFG_LINEAR),
                    GetRs(TEXTUREMAG, 2),
                    Sampler(0, samp::MAGFILTER, filter::LINEAR),
                ],
            ),
            (
                "LR-T3",
                vec![
                    Rs(TEXTUREMAG, 2),
                    Ts(0, MAG, TFG_FLATCUBIC),
                    GetTs(0, MAG, TFG_FLATCUBIC),
                    GetRs(TEXTUREMAG, 2),
                    Sampler(0, samp::MAGFILTER, filter::LINEAR),
                ],
            ),
            (
                "LR-T4",
                vec![
                    Ts(1, MAG, TFG_GAUSSIANCUBIC),
                    Rs(TEXTUREMAG, 1),
                    GetTs(1, MAG, TFG_GAUSSIANCUBIC),
                    GetTs(0, MAG, TFG_POINT),
                    Sampler(1, samp::MAGFILTER, filter::LINEAR),
                    Sampler(0, samp::MAGFILTER, filter::POINT),
                ],
            ),
            ("LR-T5", lr_t5),
            ("LR-T6", lr_t6),
            (
                "LR-T7",
                vec![
                    RsBad(TEXTUREMAG, 0),
                    RsBad(TEXTUREMAG, 7),
                    RsBad(TEXTUREMIN, 7),
                    GetRs(TEXTUREMAG, 1),
                    GetRs(TEXTUREMIN, 1),
                    Writes(0),
                ],
            ),
            (
                "LR-T8",
                vec![
                    Ts(0, MIN, TFN_ANISOTROPIC),
                    Ts(0, MIP, TFP_LINEAR),
                    GetRs(TEXTUREMIN, 6),
                ],
            ),
            (
                "LR-T9",
                vec![
                    Ts(0, ADDRESS, CLAMP),
                    Rs(TEXTUREADDRESSU, MIRROR),
                    GetTs(0, ADDRESSU, MIRROR),
                    GetTs(0, ADDRESSV, WRAP),
                    GetTs(0, ADDRESS, CLAMP),
                    GetRs(TEXTUREADDRESS, CLAMP),
                    GetRs(TEXTUREADDRESSV, WRAP),
                    Sampler(0, samp::ADDRESSU, MIRROR),
                    Sampler(0, samp::ADDRESSV, CLAMP),
                ],
            ),
            (
                "LR-T10",
                vec![
                    Rs(TEXTUREADDRESS, BORDER),
                    GetTs(0, ADDRESS, BORDER),
                    GetTs(0, ADDRESSU, WRAP),
                    GetTs(0, ADDRESSV, WRAP),
                    GetTs(1, ADDRESS, WRAP),
                    Sampler(0, samp::ADDRESSU, BORDER),
                    Sampler(0, samp::ADDRESSV, BORDER),
                    Writes(2),
                ],
            ),
            (
                "LR-T11",
                vec![
                    Rs(BORDERCOLOR, 0x00ff_0000),
                    Rs(MIPMAPLODBIAS, (-1.0f32).to_bits()),
                    Rs(ANISOTROPY, 4),
                    GetTs(0, d3dtss::BORDERCOLOR, 0x00ff_0000),
                    GetTs(0, d3dtss::MIPMAPLODBIAS, 0xbf80_0000),
                    GetTs(0, d3dtss::MAXANISOTROPY, 4),
                    GetRs(BORDERCOLOR, 0x00ff_0000),
                    GetRs(MIPMAPLODBIAS, 0xbf80_0000),
                    GetRs(ANISOTROPY, 4),
                    Sampler(0, samp::BORDERCOLOR, 0x00ff_0000),
                    Sampler(0, samp::MIPMAPLODBIAS, 0xbf80_0000),
                    Sampler(0, samp::MAXANISOTROPY, 4),
                ],
            ),
            (
                "LR-T12",
                vec![
                    Rs(WRAPU, 1),
                    Rs(STIPPLEPATTERN07, 0x1234),
                    GetRs(WRAPU, 1),
                    GetRs(STIPPLEPATTERN07, 0x1234),
                    Writes(0),
                    RsBad(TEXTUREHANDLE, 1),
                    GetRsBad(TEXTUREHANDLE),
                    RsBad(TEXTUREMAPBLEND, 1),
                    GetRsBad(TEXTUREMAPBLEND),
                    Writes(0),
                ],
            ),
            ("LR-T13", lr_t13),
            ("LR-T14", lr_t14),
            (
                "LR-T15",
                vec![
                    Rs(TEXTUREMAG, 2),
                    Create(Kind::All),
                    Ts(0, MAG, TFG_POINT),
                    Apply,
                    GetRs(TEXTUREMAG, 2),
                    GetTs(0, MAG, TFG_LINEAR),
                    Sampler(0, samp::MAGFILTER, filter::LINEAR),
                ],
            ),
            (
                "LR-T16",
                vec![
                    Ts(0, MAG, TFG_LINEAR),
                    Create(Kind::All),
                    Ts(0, MAG, TFG_GAUSSIANCUBIC),
                    Capture,
                    Ts(0, MAG, TFG_POINT),
                    Apply,
                    GetTs(0, MAG, TFG_GAUSSIANCUBIC),
                    Sampler(0, samp::MAGFILTER, filter::LINEAR),
                ],
            ),
            (
                "LR-T17",
                vec![
                    Begin,
                    Ts(0, MAG, TFG_LINEAR),
                    End,
                    Ts(0, MAG, TFG_FLATCUBIC),
                    Rs(ZBIAS, 5),
                    Capture,
                    Ts(0, MAG, TFG_POINT),
                    Rs(ZBIAS, 0),
                    Apply,
                    GetTs(0, MAG, TFG_FLATCUBIC),
                    GetRs(ZBIAS, 0),
                    DepthBias(0),
                ],
            ),
            (
                "LR-T18",
                vec![
                    Rs(WRAPU, 1),
                    Create(Kind::All),
                    Rs(WRAPU, 0),
                    Apply,
                    GetRs(WRAPU, 0),
                ],
            ),
            (
                "LR-T19",
                vec![Rs(ZBIAS, 100), GetRs(ZBIAS, 100), DepthBias(100)],
            ),
            (
                "LR-T20",
                vec![
                    Ts(0, MAG, TFG_LINEAR),
                    EndErr(Error::NotInBeginStateBlock),
                    Begin,
                    BeginErr(Error::InBeginStateBlock),
                    Ts(0, MAG, TFG_POINT),
                    End,
                    GetTs(0, MAG, TFG_LINEAR),
                ],
            ),
            (
                "LR-T21",
                vec![
                    Ts(0, MAG, TFG_FLATCUBIC),
                    Rs(ZBIAS, 3),
                    Create(Kind::All),
                    Ts(0, MAG, TFG_POINT),
                    Rs(ZBIAS, 7),
                    Begin,
                    ApplyErr(Error::InBeginStateBlock),
                    CaptureErr(Error::InBeginStateBlock),
                    EndInto(1),
                    GetTs(0, MAG, TFG_POINT),
                    GetRs(ZBIAS, 7),
                    Apply,
                    GetTs(0, MAG, TFG_FLATCUBIC),
                    GetRs(ZBIAS, 3),
                    Writes(4 + 8 * 11 + 1),
                    ApplySlot(1),
                    Writes(4 + 8 * 11 + 1),
                    GetTs(0, MAG, TFG_FLATCUBIC),
                    GetRs(ZBIAS, 3),
                    ApplyNone,
                    CaptureNone,
                ],
            ),
            (
                "LR-T22",
                vec![
                    Create(Kind::All),
                    Delete(0),
                    Begin,
                    ApplyErr(Error::InBeginStateBlock),
                    CaptureErr(Error::InBeginStateBlock),
                    ApplyErr(Error::InBeginStateBlock),
                    CaptureErr(Error::InBeginStateBlock),
                    EndInto(1),
                    ApplyNone,
                    Delete(1),
                    Writes(0),
                ],
            ),
        ]
    }

    /// LR-T1 to LR-T22: every row of section J.4's answer table, in order.
    #[test]
    fn lr_t_answer_table() {
        let rows = rows();
        let names: Vec<_> = rows.iter().map(|r| r.0).collect();
        let want: Vec<_> = (1..=22).map(|i| format!("LR-T{i}")).collect();
        assert_eq!(names, want);
        for (name, calls) in &rows {
            run(name, calls);
        }
    }

    /// TS-T2 (TS-2): D3D7 state 12 sets both D3D9 address states of its stage, while the Gets of
    /// ADDRESSU and ADDRESSV keep their own values and ADDRESS's Get returns 12's value.
    #[test]
    fn ts_t2_address_sets_the_device_and_keeps_its_own_get() {
        for stage in [0, 7] {
            run(
                "TS-T2",
                &[
                    Ts(stage, ADDRESSU, WRAP),
                    Ts(stage, ADDRESSV, WRAP),
                    Ts(stage, ADDRESS, CLAMP),
                    GetTs(stage, ADDRESS, CLAMP),
                    GetTs(stage, ADDRESSU, WRAP),
                    GetTs(stage, ADDRESSV, WRAP),
                    Sampler(stage, samp::ADDRESSU, CLAMP),
                    Sampler(stage, samp::ADDRESSV, CLAMP),
                    Writes(4),
                ],
            );
        }
    }

    /// TS-T2 (TS-2), WP-25 step J4's sequence: a later Set of ADDRESSU or ADDRESSV leaves the Get
    /// of ADDRESS at its own last value, and a later Set of ADDRESS leaves theirs.
    #[test]
    fn ts_t2_j4_later_sets_keep_each_get() {
        run(
            "TS-T2 J4",
            &[
                Ts(0, ADDRESSU, WRAP),
                Ts(0, ADDRESSV, WRAP),
                Ts(0, ADDRESS, CLAMP),
                Ts(0, ADDRESSU, MIRROR),
                GetTs(0, ADDRESS, CLAMP),
                GetTs(0, ADDRESSU, MIRROR),
                GetTs(0, ADDRESSV, WRAP),
                Ts(0, ADDRESS, BORDER),
                GetTs(0, ADDRESS, BORDER),
                GetTs(0, ADDRESSU, MIRROR),
                GetTs(0, ADDRESSV, WRAP),
                Sampler(0, samp::ADDRESSU, BORDER),
                Sampler(0, samp::ADDRESSV, BORDER),
                Ts(0, ADDRESSV, MIRROR),
                GetTs(0, ADDRESS, BORDER),
                GetTs(0, ADDRESSU, MIRROR),
                GetTs(0, ADDRESSV, MIRROR),
                Sampler(0, samp::ADDRESSU, BORDER),
                Sampler(0, samp::ADDRESSV, MIRROR),
                Writes(8),
            ],
        );
    }

    /// LR-11: a capture changes only the values a block holds and adds no state, so a recorded
    /// block holding stage 0's MAGFILTER brings back neither stage 1's MAGFILTER nor ZBIAS.
    #[test]
    fn lr11_capture_adds_no_state() {
        run(
            "LR-11",
            &[
                Begin,
                Ts(0, MAG, TFG_LINEAR),
                End,
                Ts(1, MAG, TFG_GAUSSIANCUBIC),
                Rs(ZBIAS, 5),
                Capture,
                Ts(1, MAG, TFG_POINT),
                Rs(ZBIAS, 0),
                Writes(4),
                Apply,
                Writes(5),
                GetTs(0, MAG, TFG_POINT),
                GetTs(1, MAG, TFG_POINT),
                GetRs(ZBIAS, 0),
            ],
        );
    }

    /// LR-13a: while a recording runs, Capture and Apply are refused and change nothing (no Get,
    /// no device write, no held value, nothing recorded); after the recording ends the block still
    /// holds the values it was created with.
    #[test]
    fn lr13a_capture_and_apply_refused_while_recording() {
        run(
            "LR-13a",
            &[
                Ts(0, MAG, TFG_LINEAR),
                Rs(ZBIAS, 2),
                Create(Kind::All),
                Ts(0, MAG, TFG_POINT),
                Rs(ZBIAS, 6),
                Writes(4),
                Begin,
                Ts(0, MAG, TFG_FLATCUBIC),
                CaptureErr(Error::InBeginStateBlock),
                ApplyErr(Error::InBeginStateBlock),
                GetTs(0, MAG, TFG_POINT),
                GetRs(ZBIAS, 6),
                Writes(4),
                EndInto(1),
                Apply,
                GetTs(0, MAG, TFG_LINEAR),
                GetRs(ZBIAS, 2),
                Sampler(0, samp::MAGFILTER, filter::LINEAR),
                DepthBias(2),
            ],
        );
    }

    /// LR-1's retired states are each claimed by exactly one of LR-3, LR-5 or LR-6, ZBIAS is
    /// handled, and the render states between them stay the caller's.
    #[test]
    fn lr1_retired_states_and_the_callers() {
        let mut retired = vec![
            1, 3, 5, 6, 11, 12, 13, 17, 18, 21, 31, 32, 39, 43, 44, 45, 46, 49, 50, 51,
        ];
        retired.extend(64..=95);
        let s = State::new(UNIT);
        for state in 0..=300 {
            let ours = s.get_render_state(state).is_some();
            assert_eq!(
                ours,
                retired.contains(&state) || state == ZBIAS,
                "render state {state}"
            );
        }
    }

    /// LR-T23 (LR-13b): CreateStateBlock(ALL) as b; Begin; CreateStateBlock(ALL); DeleteStateBlock
    /// b; DeleteStateBlock 0; End as r; Apply b; Delete r; Delete b. The caller asks
    /// [`State::recording`] before each Create and Delete: it is true for the three inside the
    /// recording, which are refused with `D3DERR_INBEGINSTATEBLOCK` and make or delete nothing,
    /// and asking changes nothing. End, Apply b and both Deletes after it succeed.
    #[test]
    fn lr_t23_create_and_delete_refused_while_recording() {
        let mut s = State::new(UNIT);
        let mut writes = Vec::new();
        s.set_stage_state(0, MAG, TFG_LINEAR, |w| writes.push(w));
        s.set_render_state(ZBIAS, 2, |w| writes.push(w));
        assert!(!s.recording());
        let b = s.create_block(Kind::All);
        s.set_stage_state(0, MAG, TFG_POINT, |w| writes.push(w));
        s.begin_block().unwrap();
        let held = writes.len();
        // Create, Delete b and Delete 0: the caller asks first and refuses all three
        for _ in 0..3 {
            assert!(s.recording());
        }
        assert_eq!(Error::InBeginStateBlock.hresult(), 0x8876_0835);
        // the query changed nothing: the recording, the Gets and the device
        assert_eq!(s.get_stage_state(0, MAG), Some(TFG_POINT));
        assert_eq!(s.get_render_state(ZBIAS), Some(Ok(2)));
        assert_eq!(writes.len(), held);
        let r = s.end_block().unwrap();
        assert_eq!(r, Block::default());
        assert!(!s.recording());
        // b still exists and applies
        s.apply_block(Some(&b), |w| writes.push(w)).unwrap();
        assert_eq!(s.get_stage_state(0, MAG), Some(TFG_LINEAR));
    }

    /// LR-13: a refused nested Begin leaves the recording as it was: the Sets before and after
    /// it end up in the block End returns, and neither reaches the device before the Apply.
    #[test]
    fn lr13_nested_begin_keeps_the_recording() {
        run(
            "LR-13",
            &[
                Ts(0, MAG, TFG_LINEAR),
                Begin,
                Ts(0, MAG, TFG_POINT),
                BeginErr(Error::InBeginStateBlock),
                Rs(ZBIAS, 5),
                EndInto(1),
                GetTs(0, MAG, TFG_LINEAR),
                GetRs(ZBIAS, 0),
                Writes(1),
                ApplySlot(1),
                GetTs(0, MAG, TFG_POINT),
                GetRs(ZBIAS, 5),
                Writes(3),
            ],
        );
    }

    /// LR-14: WRAP0 is the caller's, and WRAPU writes nothing on its behalf.
    #[test]
    fn lr14_wrap0_is_the_callers() {
        run("LR-14", &[Rs(WRAPU, 1), NotOurs(WRAP0), Writes(0)]);
    }

    /// LR-14 for stage states: they are the module's only for TS-1 and TS-2's numbers on stages
    /// 0 to 7. Block types follow `D3DSTATEBLOCKTYPE`; LR-13's nested Begin and lone End are
    /// refused with their errors; the HRESULTs are DirectX 7's.
    #[test]
    fn scope_and_recording_guards() {
        assert_eq!(Error::InvalidParams.hresult(), 0x8007_0057);
        assert_eq!(Error::InvalidStateBlock.hresult(), 0x8876_0834);
        assert_eq!(Error::InBeginStateBlock.hresult(), 0x8876_0835);
        assert_eq!(Error::NotInBeginStateBlock.hresult(), 0x8876_0836);
        let mut s = State::new(UNIT);
        let mut writes = 0;
        for state in 0..=40 {
            let ours = (12..=21).contains(&state);
            assert_eq!(s.get_stage_state(7, state).is_some(), ours, "state {state}");
            assert_eq!(s.set_stage_state(8, state, 1, |_| writes += 1), None);
        }
        assert_eq!(s.set_stage_state(0, 1, 1, |_| writes += 1), None);
        assert_eq!(writes, 0);
        assert_eq!(s.get_stage_state(0, d3dtss::MAXMIPLEVEL), Some(0));
        assert_eq!(Kind::from_d3d(0), None);
        assert_eq!(Kind::from_d3d(1), Some(Kind::All));
        assert_eq!(Kind::from_d3d(2), Some(Kind::Pixel));
        assert_eq!(Kind::from_d3d(3), Some(Kind::Vertex));
        assert_eq!(Kind::from_d3d(4), None);
        assert_eq!(s.end_block(), Err(Error::NotInBeginStateBlock));
        assert_eq!(s.begin_block(), Ok(()));
        assert_eq!(s.begin_block(), Err(Error::InBeginStateBlock));
        assert_eq!(s.end_block(), Ok(Block::default()));
    }
}
