// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsound/LICENSE)
// Ported from Wine's dlls/dsound/mixer.c, sound3d.c, dsound.c, primary.c and dsound_convert.c:
// Copyright 1998 Marcus Meissner
// Copyright 1998 Rob Riggs
// Copyright 2000-2002 TransGaming Technologies, Inc.
// Copyright 2002-2003 Rok Mandeljc <rok.mandeljc@gimb.org>
// Copyright 2004 Robert Reif
// Copyright 2007 Peter Dons Tychsen
// Copyright 2007 Maarten Lankhorst
// Copyright 2011 Owen Rudge for CodeWeavers
// Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors.
//! DirectSound's arithmetic, independent of COM (host-testable): volume and pan (millibels and
//! 16.16 amplitude factors), speaker layouts, the 3D model (distance, cone, panning, Doppler),
//! formats (validation and copies of WAVEFORMATEX/EXTENSIBLE) and each buffer's gain matrix for
//! the mixing kernel (vmmate-dsmix).
//!
//! Semantics follow Wine's dsound (mixer.c DSOUND_RecalcVolPan / DSOUND_AmpFactorToVolPan,
//! sound3d.c DSOUND_Calc3DBuffer, dsound.c DSOUND_ParseSpeakerConfig and CreateSoundBuffer's
//! checks, primary.c DSOUND_CopyFormat, dsound_convert.c's channel mappings), whose tests are the
//! oracle. One deliberate difference: a 2D buffer's volume scales every output channel (Wine
//! leaves channels past the first two at amplitude 0 once a volume or pan is applied).

use vmmate_dsmix::{
    KIND_F32, KIND_F64, KIND_S16, KIND_S24, KIND_S32, KIND_S40, KIND_S48, KIND_S56, KIND_S64,
    KIND_U8, MAX_CH,
};

pub type Hresult = i32;

/// The WAVEFORMATEX (18 bytes) of the stream a buffer's effects process, and its DMO sample size
/// (one frame): the voice mixed to the device's format, 32-bit float, `ch` channels at `rate`.
#[must_use]
pub fn fx_stream_format(ch: u16, rate: u32) -> ([u8; 18], u32) {
    let block = ch.wrapping_mul(4);
    let mut w = [0u8; 18];
    w[0..2].copy_from_slice(&WAVE_FORMAT_IEEE_FLOAT.to_le_bytes());
    w[2..4].copy_from_slice(&ch.to_le_bytes());
    w[4..8].copy_from_slice(&rate.to_le_bytes());
    w[8..12].copy_from_slice(&rate.wrapping_mul(u32::from(block)).to_le_bytes());
    w[12..14].copy_from_slice(&block.to_le_bytes());
    w[14..16].copy_from_slice(&32u16.to_le_bytes());
    (w, u32::from(block))
}

const fn dshr(code: u32) -> Hresult {
    (0x8878_0000u32 | code) as i32
}
pub const DS_OK: Hresult = 0;
pub const S_FALSE: Hresult = 1;
pub const E_NOTIMPL: Hresult = 0x8000_4001u32 as i32;
pub const E_NOINTERFACE: Hresult = 0x8000_4002u32 as i32;
pub const E_POINTER: Hresult = 0x8000_4003u32 as i32;
pub const E_FAIL: Hresult = 0x8000_4005u32 as i32;
pub const E_OUTOFMEMORY: Hresult = 0x8007_000Eu32 as i32;
pub const E_INVALIDARG: Hresult = 0x8007_0057u32 as i32;
pub const CLASS_E_NOAGGREGATION: Hresult = 0x8004_0110u32 as i32;
pub const REGDB_E_CLASSNOTREG: Hresult = 0x8004_0154u32 as i32;
pub const E_PROP_ID_UNSUPPORTED: Hresult = 0x8007_0490u32 as i32;
pub const DSERR_ALLOCATED: Hresult = dshr(10);
pub const DSERR_CONTROLUNAVAIL: Hresult = dshr(30);
pub const DSERR_INVALIDPARAM: Hresult = E_INVALIDARG;
pub const DSERR_INVALIDCALL: Hresult = dshr(50);
pub const DSERR_PRIOLEVELNEEDED: Hresult = dshr(70);
pub const DSERR_OUTOFMEMORY: Hresult = E_OUTOFMEMORY;
pub const DSERR_UNSUPPORTED: Hresult = E_NOTIMPL;
pub const DSERR_NODRIVER: Hresult = dshr(120);
pub const DSERR_ALREADYINITIALIZED: Hresult = dshr(130);
pub const DSERR_UNINITIALIZED: Hresult = dshr(170);
pub const DSERR_OBJECTNOTFOUND: Hresult = dshr(4449);

pub const DSSCL_NORMAL: u32 = 1;
pub const DSSCL_PRIORITY: u32 = 2;
pub const DSSCL_WRITEPRIMARY: u32 = 4;

pub const DSBCAPS_PRIMARYBUFFER: u32 = 0x1;
pub const DSBCAPS_LOCHARDWARE: u32 = 0x4;
pub const DSBCAPS_LOCSOFTWARE: u32 = 0x8;
pub const DSBCAPS_CTRL3D: u32 = 0x10;
pub const DSBCAPS_CTRLFREQUENCY: u32 = 0x20;
pub const DSBCAPS_CTRLPAN: u32 = 0x40;
pub const DSBCAPS_CTRLVOLUME: u32 = 0x80;
pub const DSBCAPS_CTRLPOSITIONNOTIFY: u32 = 0x100;
pub const DSBCAPS_CTRLFX: u32 = 0x200;
pub const DSBCAPS_MUTE3DATMAXDISTANCE: u32 = 0x20000;
pub const DSBCAPS_LOCDEFER: u32 = 0x40000;

pub const DSBPLAY_LOOPING: u32 = 1;
pub const DSBSTATUS_PLAYING: u32 = 1;
pub const DSBSTATUS_LOOPING: u32 = 4;
pub const DSBSTATUS_LOCSOFTWARE: u32 = 0x10;
pub const DSBLOCK_FROMWRITECURSOR: u32 = 1;
pub const DSBLOCK_ENTIREBUFFER: u32 = 2;
pub const DSBPN_OFFSETSTOP: u32 = u32::MAX;
pub const DSBSIZE_MIN: u32 = 4;
pub const DSBSIZE_MAX: u32 = 0x0FFF_FFFF;
pub const DSBFREQUENCY_MIN: u32 = 100;
pub const DSBFREQUENCY_MAX: u32 = 200_000;
pub const DSBVOLUME_MIN: i32 = -10000;
pub const DSBVOLUME_MAX: i32 = 0;
pub const DSBPAN_LEFT: i32 = -10000;
pub const DSBPAN_RIGHT: i32 = 10000;

pub const DSCAPS_PRIMARYMONO: u32 = 0x1;
pub const DSCAPS_PRIMARYSTEREO: u32 = 0x2;
pub const DSCAPS_PRIMARY8BIT: u32 = 0x4;
pub const DSCAPS_PRIMARY16BIT: u32 = 0x8;
pub const DSCAPS_CONTINUOUSRATE: u32 = 0x10;
pub const DSCAPS_CERTIFIED: u32 = 0x40;
pub const DSCAPS_SECONDARYMONO: u32 = 0x100;
pub const DSCAPS_SECONDARYSTEREO: u32 = 0x200;
pub const DSCAPS_SECONDARY8BIT: u32 = 0x400;
pub const DSCAPS_SECONDARY16BIT: u32 = 0x800;

pub const DSSPEAKER_HEADPHONE: u32 = 1;
pub const DSSPEAKER_MONO: u32 = 2;
pub const DSSPEAKER_QUAD: u32 = 3;
pub const DSSPEAKER_STEREO: u32 = 4;
pub const DSSPEAKER_5POINT1_BACK: u32 = 6;
pub const DSSPEAKER_5POINT1_SURROUND: u32 = 9;
pub const DSSPEAKER_GEOMETRY_WIDE: u32 = 0x14;

#[must_use]
pub const fn speaker_combined(c: u32, g: u32) -> u32 {
    (c & 0xff) | ((g & 0xff) << 16)
}

pub const DS3DMODE_NORMAL: u32 = 0;
pub const DS3DMODE_HEADRELATIVE: u32 = 1;
pub const DS3D_IMMEDIATE: u32 = 0;
pub const DS3D_DEFAULTCONEANGLE: u32 = 360;
pub const DS3D_DEFAULTMAXDISTANCE: f32 = 1_000_000_000.0;
const DEFAULT_VELOCITY: f32 = 360.0;

pub const DSFXR_PRESENT: u32 = 0;
pub const DSFXR_LOCSOFTWARE: u32 = 2;
pub const DSFXR_FAILED: u32 = 4;
pub const DSFXR_UNKNOWN: u32 = 5;

pub const WAVE_FORMAT_PCM: u16 = 1;
pub const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
pub const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// KSDATAFORMAT_SUBTYPE_PCM / _IEEE_FLOAT ({0000000X-0000-0010-8000-00aa00389b71}) as bytes.
pub const SUBTYPE_PCM: [u8; 16] = guid_bytes(
    0x0000_0001,
    0,
    0x10,
    [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71],
);
pub const SUBTYPE_FLOAT: [u8; 16] = guid_bytes(
    0x0000_0003,
    0,
    0x10,
    [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71],
);

#[must_use]
pub const fn guid_bytes(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> [u8; 16] {
    let a = d1.to_le_bytes();
    let b = d2.to_le_bytes();
    let c = d3.to_le_bytes();
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d4[0], d4[1], d4[2], d4[3], d4[4], d4[5],
        d4[6], d4[7],
    ]
}

// ---------------------------------------------------------------------------------------------
// Volume and pan

/// A buffer's (or the primary's) volume and pan, and the amplitude factors (16.16) per channel.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VolPan {
    pub amp: [u32; 6],
    pub vol: i32,
    pub pan: i32,
}

fn mb_to_amp(mb: f64) -> u32 {
    (2f64.powf(mb / 600.0) * 65535.0) as u32
}

impl VolPan {
    /// Left/right factors from volume and pan (DSOUND_RecalcVolPan).
    pub fn recalc(&mut self) {
        let l = f64::from(self.vol - self.pan.max(0));
        self.amp[0] = mb_to_amp(l);
        let r = f64::from(self.vol + self.pan.min(0));
        self.amp[1] = mb_to_amp(r);
    }

    /// Volume and pan back from the left/right factors (DSOUND_AmpFactorToVolPan).
    pub fn from_amp(&mut self) {
        let to_mb = |a: u32| {
            if a == 0 {
                -10000.0
            } else {
                600.0 * (f64::from(a) / 65535.0).ln() / 2f64.ln()
            }
        };
        let left = to_mb(self.amp[0]);
        let right = to_mb(self.amp[1]);
        self.vol = (if left < right { right } else { left }) as i32;
        if self.vol < -10000 {
            self.vol = -10000;
        }
        self.pan = (right - left) as i32;
        if self.pan < -10000 {
            self.pan = -10000;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Speakers

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Speakers {
    pub config: u32,
    pub angles: [f32; 6],
    pub num: [usize; 6],
    pub count: usize,
    pub lfe: Option<usize>,
}

impl Speakers {
    /// DSOUND_ParseSpeakerConfig: angles (radians) and channel numbers of a configuration.
    #[must_use]
    pub fn parse(config: u32) -> Speakers {
        let d = |deg: f32| deg * std::f32::consts::PI / 180.0;
        let mut s = Speakers {
            config,
            angles: [0.0; 6],
            num: [0; 6],
            count: 2,
            lfe: None,
        };
        match config & 0xff {
            DSSPEAKER_MONO => {
                s.count = 1;
            }
            DSSPEAKER_QUAD => {
                s.angles[..4].copy_from_slice(&[d(-135.0), d(-45.0), d(45.0), d(135.0)]);
                s.num[..4].copy_from_slice(&[2, 0, 1, 3]);
                s.count = 4;
            }
            DSSPEAKER_5POINT1_BACK | DSSPEAKER_5POINT1_SURROUND => {
                let a = if config & 0xff == DSSPEAKER_5POINT1_BACK {
                    [d(-135.0), d(-45.0), 0.0, d(45.0), d(135.0), 9999.0]
                } else {
                    [d(-90.0), d(-30.0), 0.0, d(30.0), d(90.0), 9999.0]
                };
                s.angles = a;
                s.num = [4, 0, 2, 1, 5, 3];
                s.count = 6;
                s.lfe = Some(3);
            }
            DSSPEAKER_STEREO | DSSPEAKER_HEADPHONE => {
                s.angles[..2].copy_from_slice(&[d(-90.0), d(90.0)]);
                s.num[..2].copy_from_slice(&[0, 1]);
            }
            _ => {
                // Wine keeps the previous layout for an unknown configuration; the stereo one here
                s.angles[..2].copy_from_slice(&[d(-90.0), d(90.0)]);
                s.num[..2].copy_from_slice(&[0, 1]);
            }
        }
        s
    }
}

pub const KSAUDIO_SPEAKER_MONO: u32 = 0x4;
pub const KSAUDIO_SPEAKER_STEREO: u32 = 0x3;
pub const KSAUDIO_SPEAKER_QUAD: u32 = 0x33;
pub const KSAUDIO_SPEAKER_5POINT1: u32 = 0x3f;
pub const KSAUDIO_SPEAKER_5POINT1_SURROUND: u32 = 0x60f;

/// DSOUND_FindSpeakerConfig: the configuration for an endpoint's physical speakers and a
/// channel count (0: any).
#[must_use]
pub fn find_speaker_config(phys: Option<u32>, channels: u32) -> u32 {
    let def = speaker_combined(DSSPEAKER_STEREO, DSSPEAKER_GEOMETRY_WIDE);
    let Some(p) = phys else { return def };
    let has = |m: u32| p & m == m;
    if (channels >= 6 || channels == 0) && has(KSAUDIO_SPEAKER_5POINT1) {
        DSSPEAKER_5POINT1_BACK
    } else if (channels >= 6 || channels == 0) && has(KSAUDIO_SPEAKER_5POINT1_SURROUND) {
        DSSPEAKER_5POINT1_SURROUND
    } else if (channels >= 4 || channels == 0) && has(KSAUDIO_SPEAKER_QUAD) {
        DSSPEAKER_QUAD
    } else if (channels >= 2 || channels == 0) && has(KSAUDIO_SPEAKER_STEREO) {
        def
    } else if has(KSAUDIO_SPEAKER_MONO) {
        DSSPEAKER_MONO
    } else {
        def
    }
}

/// The channel mask of a speaker configuration (primary.c speaker_config_to_channel_mask).
#[must_use]
pub fn speaker_mask(config: u32) -> u32 {
    match config & 0xff {
        DSSPEAKER_MONO => 0x4,
        DSSPEAKER_QUAD => 0x33,
        DSSPEAKER_5POINT1_BACK => 0x3f,
        _ => 0x3,
    }
}

// ---------------------------------------------------------------------------------------------
// 3D

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

impl Vec3 {
    #[must_use]
    pub const fn new(x: f32, y: f32, z: f32) -> Vec3 {
        Vec3 { x, y, z }
    }
    fn dot(self, b: Vec3) -> f32 {
        let c = self.x * b.x + self.y * b.y + self.z * b.z;
        if c.is_nan() { 0.0 } else { c }
    }
    fn cross(self, b: Vec3) -> Vec3 {
        let c = Vec3::new(
            self.y * b.z - self.z * b.y,
            self.z * b.x - self.x * b.z,
            self.x * b.y - self.y * b.x,
        );
        if c.x.is_nan() || c.y.is_nan() || c.z.is_nan() {
            Vec3::default()
        } else {
            c
        }
    }
    fn len(self) -> f32 {
        self.dot(self).sqrt()
    }
    /// b - a (VectorBetweenTwoPoints(a, b))
    fn between(a: Vec3, b: Vec3) -> Vec3 {
        let c = Vec3::new(b.x - a.x, b.y - a.y, b.z - a.z);
        if c.x.is_nan() || c.y.is_nan() || c.z.is_nan() {
            Vec3::default()
        } else {
            c
        }
    }
    fn is_zero(self) -> bool {
        self.x == 0.0 && self.y == 0.0 && self.z == 0.0
    }
}

fn angle_rad(a: Vec3, b: Vec3) -> f32 {
    let la = a.len();
    let lb = b.len();
    if la == 0.0 || lb == 0.0 {
        return 0.0;
    }
    let cos = a.dot(b) / (la * lb);
    if cos > 1.0 {
        0.0
    } else if cos < -1.0 {
        std::f32::consts::PI
    } else {
        cos.acos()
    }
}

/// The angle between two vectors in degrees (the listener orientation check).
#[must_use]
pub fn angle_deg(a: Vec3, b: Vec3) -> f32 {
    angle_rad(a, b) * (360.0 / (2.0 * std::f32::consts::PI))
}

/// DS3DLISTENER.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Listener {
    pub size: u32,
    pub position: Vec3,
    pub velocity: Vec3,
    pub front: Vec3,
    pub top: Vec3,
    pub distance_factor: f32,
    pub rolloff_factor: f32,
    pub doppler_factor: f32,
}

impl Default for Listener {
    fn default() -> Self {
        Listener {
            size: std::mem::size_of::<Listener>() as u32,
            position: Vec3::default(),
            velocity: Vec3::default(),
            front: Vec3::new(0.0, 0.0, 1.0),
            top: Vec3::new(0.0, 1.0, 0.0),
            distance_factor: 1.0,
            rolloff_factor: 1.0,
            doppler_factor: 1.0,
        }
    }
}

/// DS3DBUFFER.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Buffer3d {
    pub size: u32,
    pub position: Vec3,
    pub velocity: Vec3,
    pub inside_cone: u32,
    pub outside_cone: u32,
    pub cone_orientation: Vec3,
    pub cone_outside_volume: i32,
    pub min_distance: f32,
    pub max_distance: f32,
    pub mode: u32,
}

impl Default for Buffer3d {
    fn default() -> Self {
        Buffer3d {
            size: std::mem::size_of::<Buffer3d>() as u32,
            position: Vec3::default(),
            velocity: Vec3::default(),
            inside_cone: DS3D_DEFAULTCONEANGLE,
            outside_cone: DS3D_DEFAULTCONEANGLE,
            cone_orientation: Vec3::default(),
            cone_outside_volume: 0,
            min_distance: 1.0,
            max_distance: DS3D_DEFAULTMAXDISTANCE,
            mode: DS3DMODE_NORMAL,
        }
    }
}

/// What the 3D model sets on a buffer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Calc3d {
    pub volpan: VolPan,
    /// the playing frequency (None: unchanged, the max-distance mute)
    pub freq: Option<u32>,
}

/// DSOUND_Calc3DBuffer.
#[must_use]
#[allow(
    clippy::too_many_arguments,
    reason = "the 3D model's inputs, one call site"
)]
pub fn calc_3d(
    b: &Buffer3d,
    vol3d: i32,
    freq3d: u32,
    flags: u32,
    l: &Listener,
    sp: &Speakers,
    dev_ch: usize,
    current: VolPan,
) -> Calc3d {
    let mut vp = current;
    let (dist_v, rel_vel) = match b.mode {
        DS3DMODE_NORMAL => (
            Vec3::between(l.position, b.position),
            Vec3::between(l.velocity, b.velocity),
        ),
        DS3DMODE_HEADRELATIVE => (b.position, b.velocity),
        _ => {
            vp.vol = vol3d;
            vp.recalc();
            return Calc3d {
                volpan: vp,
                freq: Some(freq3d),
            };
        }
    };
    let mut dist = dist_v.len();
    if dist > b.max_distance {
        if flags & DSBCAPS_MUTE3DATMAXDISTANCE != 0 {
            vp.vol = DSBVOLUME_MIN;
            vp.recalc();
            return Calc3d {
                volpan: vp,
                freq: None,
            };
        }
        dist = b.max_distance;
    }
    if dist < b.min_distance {
        dist = b.min_distance;
    }
    dist = b.min_distance + (dist - b.min_distance) * l.rolloff_factor;
    let mut vol = vol3d as f32;
    vol -= ((dist / b.min_distance * dist / b.min_distance).log10()) * 1000.0;
    if !b.cone_orientation.is_zero() {
        let inv = Vec3::new(-dist_v.x, -dist_v.y, -dist_v.z);
        let mut ang = angle_deg(b.cone_orientation, inv);
        if b.inside_cone != b.outside_cone {
            let inside = b.inside_cone / 2;
            let mut outside = b.outside_cone / 2;
            if outside == inside {
                outside += 1;
            }
            if ang < inside as f32 {
                ang = inside as f32;
            }
            if ang > outside as f32 {
                ang = outside as f32;
            }
            vol += ((ang - inside as f32) / (outside as f32 - inside as f32))
                * b.cone_outside_volume as f32;
        }
    }
    vp.vol = vol as i32;
    let ingain = (2f64.powf(f64::from(vp.vol) / 600.0) * 65535.0) as f32;
    if dev_ch == 1 {
        vp.amp[0] = ingain as u32;
        return Calc3d {
            volpan: vp,
            freq: None,
        };
    }
    let pi = std::f32::consts::PI;
    let mut angle = if dist_v.is_zero() {
        0.0
    } else {
        let left = l.front.cross(l.top);
        let mut a = angle_rad(left, dist_v);
        let a2 = angle_rad(l.front, dist_v);
        if a2 > std::f32::consts::FRAC_PI_2 {
            a = -a;
        }
        a -= std::f32::consts::FRAC_PI_2;
        if a < -pi {
            a += 2.0 * pi;
        }
        a
    };
    let mut freq = freq3d;
    if b.velocity.len() == 0.0 && l.velocity.len() == 0.0 {
        // no Doppler
    } else if !rel_vel.is_zero() && !dist_v.is_zero() {
        let dl = dist_v.len();
        let rv = if dl != 0.0 {
            rel_vel.dot(dist_v) / dl
        } else {
            0.0
        };
        let factor = l.distance_factor * l.doppler_factor;
        let lim = (rv * factor).clamp(-DEFAULT_VELOCITY / 2.0, DEFAULT_VELOCITY / 2.0);
        let f = freq3d as f32 * (DEFAULT_VELOCITY / (DEFAULT_VELOCITY + lim));
        freq = (f as u32).clamp(DSBFREQUENCY_MIN, DSBFREQUENCY_MAX);
    }
    for a in vp.amp.iter_mut().take(dev_ch.min(6)) {
        *a = 0;
    }
    let mut main = dev_ch.min(6);
    if let Some(lfe) = sp.lfe {
        vp.amp[lfe] = ingain as u32;
        main -= 1;
    }
    let mut i = 0;
    while i + 1 < main {
        if angle >= sp.angles[i] && angle < sp.angles[i + 1] {
            let a = (angle - sp.angles[i]) / (sp.angles[i + 1] - sp.angles[i]);
            vp.amp[sp.num[i]] = ((1.0 - a).sqrt() * ingain) as u32;
            vp.amp[sp.num[i + 1]] = (a.sqrt() * ingain) as u32;
            return Calc3d {
                volpan: vp,
                freq: Some(freq),
            };
        }
        i += 1;
    }
    if angle < sp.angles[0] {
        angle += pi * 2.0;
    }
    let a = (angle - sp.angles[i]) / (pi * 2.0 + sp.angles[0] - sp.angles[i]);
    vp.amp[sp.num[i]] = ((1.0 - a).sqrt() * ingain) as u32;
    vp.amp[sp.num[0]] = (a.sqrt() * ingain) as u32;
    Calc3d {
        volpan: vp,
        freq: Some(freq),
    }
}

// ---------------------------------------------------------------------------------------------
// Formats

/// The fields of a WAVEFORMATEX (and the EXTENSIBLE tail) read from bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Wfx {
    pub tag: u16,
    pub channels: u16,
    pub rate: u32,
    pub avg: u32,
    pub block: u16,
    pub bits: u16,
    pub cb: u16,
    pub valid_bits: u16,
    pub mask: u32,
    pub sub: [u8; 16],
}

impl Wfx {
    /// # Safety
    /// `p` points to a WAVEFORMATEX, and to cbSize more bytes when the tag is not PCM.
    #[must_use]
    pub unsafe fn read(p: *const u8) -> Wfx {
        // SAFETY: the caller's contract (a WAVEFORMATEX is 18 bytes, unaligned reads).
        let rd16 = |o: usize| unsafe { (p.add(o) as *const u16).read_unaligned() };
        // SAFETY: as above.
        let rd32 = |o: usize| unsafe { (p.add(o) as *const u32).read_unaligned() };
        let tag = rd16(0);
        let cb = if tag == WAVE_FORMAT_PCM { 0 } else { rd16(16) };
        let mut w = Wfx {
            tag,
            channels: rd16(2),
            rate: rd32(4),
            avg: rd32(8),
            block: rd16(12),
            bits: rd16(14),
            cb,
            valid_bits: 0,
            mask: 0,
            sub: [0; 16],
        };
        if tag == WAVE_FORMAT_EXTENSIBLE && cb >= 22 {
            w.valid_bits = rd16(18);
            w.mask = rd32(20);
            // SAFETY: cbSize >= 22 covers the SubFormat GUID at offset 24.
            unsafe { std::ptr::copy_nonoverlapping(p.add(24), w.sub.as_mut_ptr(), 16) };
        }
        w
    }

    #[must_use]
    pub fn is_float(&self) -> bool {
        self.tag == WAVE_FORMAT_IEEE_FLOAT
            || (self.tag == WAVE_FORMAT_EXTENSIBLE && self.sub == SUBTYPE_FLOAT)
    }

    /// The kernel's sample kind (vmmate-dsmix KIND_*).
    #[must_use]
    pub fn kind(&self) -> u32 {
        if self.is_float() {
            if self.bits == 64 { KIND_F64 } else { KIND_F32 }
        } else {
            // check_secondary admits whole bytes of 8..=64 bits; wider than 32 mixes the top 32
            match self.bits {
                8 => KIND_U8,
                16 => KIND_S16,
                24 => KIND_S24,
                40 => KIND_S40,
                48 => KIND_S48,
                56 => KIND_S56,
                64 => KIND_S64,
                _ => KIND_S32,
            }
        }
    }
}

/// DSOUND_CopyFormat: PCM keeps 16 bytes and cbSize 0; others keep cbSize more; PCM block
/// alignment recomputed.
///
/// # Safety
/// As [`Wfx::read`].
#[must_use]
pub unsafe fn copy_format(p: *const u8) -> Vec<u8> {
    // SAFETY: the caller's contract.
    let w = unsafe { Wfx::read(p) };
    let mut v;
    if w.tag == WAVE_FORMAT_PCM {
        v = vec![0u8; 18];
        // SAFETY: a PCMWAVEFORMAT is 16 bytes.
        unsafe { std::ptr::copy_nonoverlapping(p, v.as_mut_ptr(), 16) };
    } else {
        v = vec![0u8; 18 + w.cb as usize];
        // SAFETY: 18 + cbSize bytes (the caller's contract).
        unsafe { std::ptr::copy_nonoverlapping(p, v.as_mut_ptr(), v.len()) };
    }
    if w.tag == WAVE_FORMAT_PCM || (w.tag == WAVE_FORMAT_EXTENSIBLE && w.sub == SUBTYPE_PCM) {
        let b = (u32::from(w.channels) * u32::from(w.bits) / 8) as u16;
        v[12..14].copy_from_slice(&b.to_le_bytes());
    }
    v
}

/// CreateSoundBuffer's checks of a secondary buffer's format and flags (dsound.c).
#[must_use]
pub fn check_secondary(w: &Wfx, flags: u32, from8: bool) -> Hresult {
    if w.tag != WAVE_FORMAT_PCM
        && w.tag != WAVE_FORMAT_IEEE_FLOAT
        && w.tag != WAVE_FORMAT_EXTENSIBLE
    {
        return E_NOTIMPL;
    }
    if w.bits < 8
        || !w.bits.is_multiple_of(8)
        || w.channels == 0
        || w.rate == 0
        || w.avg == 0
        || u32::from(w.block) != u32::from(w.channels) * u32::from(w.bits) / 8
    {
        return DSERR_INVALIDPARAM;
    }
    if w.channels > 2 && w.tag != WAVE_FORMAT_EXTENSIBLE {
        return DSERR_INVALIDPARAM;
    }
    if w.tag == WAVE_FORMAT_EXTENSIBLE {
        if w.cb < 22 {
            return DSERR_INVALIDPARAM;
        }
        if w.cb > 22 && !((w.sub == SUBTYPE_PCM || w.sub == SUBTYPE_FLOAT) && w.cb == 40) {
            return DSERR_CONTROLUNAVAIL;
        }
        if w.sub != SUBTYPE_PCM && w.sub != SUBTYPE_FLOAT {
            return DSERR_INVALIDPARAM;
        }
        if w.valid_bits > w.bits {
            return DSERR_INVALIDPARAM;
        }
    }
    // float samples are 32 or 64 bits (Wine reads any float buffer as 32-bit floats, past the
    // frame of a narrower one)
    if w.is_float() && w.bits != 32 && w.bits != 64 {
        return DSERR_INVALIDPARAM;
    }
    if from8 && flags & DSBCAPS_CTRL3D != 0 && w.channels != 1 {
        return DSERR_INVALIDPARAM;
    }
    if from8 && flags & DSBCAPS_CTRL3D != 0 && flags & DSBCAPS_CTRLPAN != 0 {
        return DSERR_INVALIDPARAM;
    }
    DS_OK
}

/// The primary buffer's SetFormat checks (primary.c primarybuffer_SetFormat).
#[must_use]
pub fn check_primary_format(w: &Wfx) -> Hresult {
    if w.bits < 8
        || !w.bits.is_multiple_of(8)
        || w.channels == 0
        || w.rate == 0
        || w.avg == 0
        || u32::from(w.block) != u32::from(w.channels) * u32::from(w.bits) / 8
    {
        return DSERR_INVALIDPARAM;
    }
    if w.tag == WAVE_FORMAT_EXTENSIBLE && w.valid_bits > w.bits {
        return DSERR_INVALIDPARAM;
    }
    if w.channels > 2 && w.tag != WAVE_FORMAT_EXTENSIBLE {
        return DSERR_ALLOCATED;
    }
    DS_OK
}

/// How far the mixer runs ahead on a client, and how long it waits for the client's event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MixTiming {
    pub frag_frames: u32,
    pub ac_frames: u32,
    pub sleep_ms: u32,
}

fn timing_sleep_ms(period_ms: u32) -> u32 {
    if period_ms < 3 { 5 } else { period_ms * 5 / 2 }
}

/// Wine's DSOUND_ReopenDevice: the fragment is GetStreamLatency's answer (`latency`, 100 ns), which
/// on our driver also holds the device's latency and I/O buffer; the mixer runs 3 of them ahead.
pub fn classic_timing(rate: u32, latency: i64, acbuf: u32) -> MixTiming {
    let period_ms = ((latency + 9999) / 10000).max(0) as u32;
    let frag = ((i128::from(rate) * i128::from(latency) + 5_000_000) / 10_000_000) as u32;
    MixTiming {
        frag_frames: frag,
        ac_frames: acbuf.min(3 * frag),
        sleep_ms: timing_sleep_ms(period_ms),
    }
}

/// The period of the low-latency client: 5 ms at the client's rate.
pub fn lowlat_period_frames(rate: u32) -> u32 {
    (rate / 200).max(1)
}

/// VMMATE_AUDIO_LOWLAT=1: the fragment is what the mixer must make good between two wakes. The
/// driver sizes the client's ring (`acbuf`) from the device's I/O buffer D: 3 periods, or a period
/// and 2 D on a device slower than the period (vmmate-audio's `ring_duration`). So the mixer runs
/// a period and one D ahead: 2 periods at D <= period (the write lead of 10 ms stays ahead of that
/// at 5 ms). `grow_ahead` handles a device that turns out slower than the driver knew.
pub fn lowlat_timing(rate: u32, period_frames: u32, acbuf: u32) -> MixTiming {
    let ahead = (2 * period_frames).max(acbuf.saturating_add(period_frames) / 2);
    let frag = ahead.saturating_sub(period_frames).max(period_frames);
    let frag_ms = (u64::from(frag) * 1000).div_ceil(u64::from(rate.max(1))) as u32;
    MixTiming {
        frag_frames: frag,
        ac_frames: acbuf.min(ahead),
        sleep_ms: timing_sleep_ms(frag_ms),
    }
}

/// The mixer found the client's ring drained (`pad` frames left, having queued some): it runs too
/// little ahead of this device. One fragment more each time, at most the whole ring.
pub fn grow_ahead(ac_frames: u32, frag_frames: u32, ac_max: u32, queued: u32, pad: u32) -> u32 {
    if ac_max != 0 && queued != 0 && pad == 0 {
        ac_frames
            .saturating_add(frag_frames)
            .clamp(ac_frames, ac_max.max(ac_frames))
    } else {
        ac_frames
    }
}

/// Passes in a row without a drain before the mixer may run a fragment less ahead (at 5-20 ms a
/// pass, about 1.3-5 s).
pub const SHRINK_AFTER: u32 = 256;
/// The longest stable period a shrink waits for once shrinks have drained the ring: SHRINK_AFTER
/// doubled up to 64 times over (about 1.4-5.5 min).
pub const SHRINK_AFTER_MAX: u32 = SHRINK_AFTER << 6;

/// What [`adapt_ahead`] keeps between passes: passes since the ring last drained, the least the
/// ring held at a wake in that time, the stable passes a shrink needs, and whether the last change
/// was a shrink not yet proven by a stable period.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AheadTrack {
    pub stable: u32,
    pub min_pad: u32,
    pub need: u32,
    pub shrunk: bool,
}

impl Default for AheadTrack {
    fn default() -> Self {
        AheadTrack {
            stable: 0,
            min_pad: 0,
            need: SHRINK_AFTER,
            shrunk: false,
        }
    }
}

/// [`grow_ahead`], and back down: after `need` passes (first [`SHRINK_AFTER`]) in which the ring
/// always held more than two fragments at a wake (so with one fragment less it would still have
/// held a fragment), one fragment less, never below `base` (what the timing first gave). A drain
/// restarts the count, and a drain that follows a shrink doubles `need` (up to
/// [`SHRINK_AFTER_MAX`]), so a timing that needs the larger size settles instead of dropping out
/// every few seconds. `ac_max` 0: the classic path, unchanged.
pub fn adapt_ahead(
    ac_frames: u32,
    frag_frames: u32,
    base: u32,
    ac_max: u32,
    queued: u32,
    pad: u32,
    t: &mut AheadTrack,
) -> u32 {
    if ac_max == 0 || queued == 0 {
        return ac_frames;
    }
    if pad == 0 {
        if t.shrunk {
            t.need = t.need.saturating_mul(2).min(SHRINK_AFTER_MAX);
        }
        t.shrunk = false;
        t.stable = 0;
        t.min_pad = 0;
        return grow_ahead(ac_frames, frag_frames, ac_max, queued, pad);
    }
    t.min_pad = if t.stable == 0 {
        pad
    } else {
        t.min_pad.min(pad)
    };
    t.stable += 1;
    if t.stable < t.need {
        return ac_frames;
    }
    let margin = t.min_pad > frag_frames.saturating_mul(2);
    t.stable = 0;
    t.min_pad = 0;
    t.shrunk = margin && ac_frames > base;
    if t.shrunk {
        ac_frames.saturating_sub(frag_frames).max(base)
    } else {
        ac_frames
    }
}

/// A WAVEFORMATEXTENSIBLE (40 bytes).
#[must_use]
#[allow(clippy::too_many_arguments, reason = "the structure's fields")]
pub fn wfx_ext(
    channels: u16,
    rate: u32,
    bits: u16,
    valid: u16,
    mask: u32,
    sub: [u8; 16],
) -> Vec<u8> {
    // Wine's int arithmetic: the product before the division, then stored to the WORD and DWORD
    // fields (a primary format the app set can hold up to 65528 bits and any rate)
    let block = (u32::from(channels) * u32::from(bits) / 8) as u16;
    let mut v = Vec::with_capacity(40);
    v.extend_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes());
    v.extend_from_slice(&channels.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&rate.wrapping_mul(u32::from(block)).to_le_bytes());
    v.extend_from_slice(&block.to_le_bytes());
    v.extend_from_slice(&bits.to_le_bytes());
    v.extend_from_slice(&22u16.to_le_bytes());
    v.extend_from_slice(&valid.to_le_bytes());
    v.extend_from_slice(&mask.to_le_bytes());
    v.extend_from_slice(&sub);
    v
}

/// The default primary format: 22050 Hz, 8-bit, stereo PCM (dsound.c DirectSoundDevice_Create).
#[must_use]
pub fn default_primary_format() -> Vec<u8> {
    let mut v = vec![0u8; 40];
    v[0..2].copy_from_slice(&WAVE_FORMAT_PCM.to_le_bytes());
    v[2..4].copy_from_slice(&2u16.to_le_bytes());
    v[4..8].copy_from_slice(&22050u32.to_le_bytes());
    v[8..12].copy_from_slice(&44100u32.to_le_bytes());
    v[12..14].copy_from_slice(&2u16.to_le_bytes());
    v[14..16].copy_from_slice(&8u16.to_le_bytes());
    v
}

// ---------------------------------------------------------------------------------------------
// Gains

/// Output x input channel mapping (dsound_convert.c's put_* functions), before volume.
#[must_use]
pub fn channel_map(in_ch: usize, out_ch: usize) -> [[f32; MAX_CH]; MAX_CH] {
    let mut m = [[0f32; MAX_CH]; MAX_CH];
    let ic = in_ch.min(MAX_CH);
    let oc = out_ch.min(MAX_CH);
    if ic == oc {
        for (c, row) in m.iter_mut().enumerate().take(ic) {
            row[c] = 1.0;
        }
    } else if ic == 1 {
        if matches!(oc, 2 | 4 | 6) {
            for row in m.iter_mut().take(oc) {
                row[0] = 1.0;
            }
        } else {
            // Wine: one channel copied to output channel 0
            m[0][0] = 1.0;
        }
    } else if oc == 1 {
        m[0][..ic].fill(1.0 / ic as f32);
    } else if ic == 2 && oc == 4 {
        m[0][0] = 1.0;
        m[2][0] = 1.0;
        m[1][1] = 1.0;
        m[3][1] = 1.0;
    } else if ic == 2 && oc == 6 {
        m[0][0] = 1.0;
        m[4][0] = 1.0;
        m[1][1] = 1.0;
        m[5][1] = 1.0;
    } else if (ic == 6 || ic == 8) && oc == 2 {
        m[0][0] = 1.0;
        m[1][1] = 1.0;
        m[0][2] = 0.7;
        m[1][2] = 0.7;
        m[0][4] = 0.24;
        m[1][5] = 0.24;
        if ic == 8 {
            m[0][6] = 0.24;
            m[1][7] = 0.24;
        }
    } else if ic == 4 && oc == 2 {
        m[0][0] = 0.9;
        m[0][2] = 0.1;
        m[1][1] = 0.9;
        m[1][3] = 0.1;
    } else {
        // Wine: the first two channels, copied
        for (c, row) in m.iter_mut().enumerate().take(2.min(oc)) {
            row[c] = 1.0;
        }
    }
    m
}

/// The kernel's gain matrix for a buffer: channel mapping times the per-output-channel volume,
/// and whether anything is audible (Wine's secondarybuffer_is_audible).
#[must_use]
pub fn gains(
    flags: u32,
    vp: &VolPan,
    in_ch: usize,
    out_ch: usize,
) -> ([f32; MAX_CH * MAX_CH], bool) {
    let map = channel_map(in_ch, out_ch);
    let oc = out_ch.min(MAX_CH);
    let audible = vp.amp.iter().take(out_ch.min(6)).any(|a| *a != 0);
    let apply = (flags & DSBCAPS_CTRLPAN != 0 && vp.pan != 0)
        || (flags & DSBCAPS_CTRLVOLUME != 0 && vp.vol != 0)
        || flags & DSBCAPS_CTRL3D != 0;
    let mut amp = [1f32; MAX_CH];
    if apply {
        let rest = if flags & DSBCAPS_CTRL3D != 0 {
            0.0
        } else {
            (2f64.powf(f64::from(vp.vol) / 600.0)) as f32
        };
        for (o, a) in amp.iter_mut().enumerate().take(oc) {
            *a = if o < 6 && (o < 2 || flags & DSBCAPS_CTRL3D != 0) {
                vp.amp[o] as f32 / 65535.0
            } else {
                rest
            };
        }
    }
    let mut g = [0f32; MAX_CH * MAX_CH];
    if audible {
        for o in 0..oc {
            for i in 0..MAX_CH {
                g[o * MAX_CH + i] = map[o][i] * amp[o];
            }
        }
    }
    let any = g.iter().any(|x| *x != 0.0);
    (g, audible && any)
}

/// The notifications to signal for a play position that moved `len` bytes from `pos`
/// (DSOUND_CheckEvent). `sorted` is sorted with DSBPN_OFFSETSTOP entries first; `stopped` adds
/// those. Returns indices into `sorted`.
pub fn check_events(
    sorted: &[u32],
    pos: u32,
    len: u32,
    buflen: u32,
    stopped: bool,
    out: &mut Vec<usize>,
) {
    notify_events(
        sorted.len(),
        |k| sorted[k],
        pos,
        len,
        buflen,
        stopped,
        |i| out.push(i),
    );
}

/// A low-latency pass that moved a playing one-shot buffer `len` bytes from `old` to `new`: where
/// its notifications stop until the pass that ends the buffer, when less than a pass is left (an
/// application woken by one of the tail's then sees the buffer stopped, as on Windows; Wine's
/// dsound test dsound.c:1779). None: the whole range fires now.
pub fn notify_hold(old: u32, new: u32, len: u32, buflen: u32) -> Option<u32> {
    (new >= old && buflen - new < len).then(|| old.max(buflen - len))
}

/// [`check_events`] over `n` sorted offsets read through `at`, handing each index to `fire`: the
/// mixer's form, which reads a voice's (offset, event) pairs in place and allocates nothing.
pub fn notify_events(
    n: usize,
    at: impl Fn(usize) -> u32,
    pos: u32,
    len: u32,
    buflen: u32,
    stopped: bool,
    mut fire: impl FnMut(usize),
) {
    if n == 0 {
        return;
    }
    let mut first = 0;
    while first < n && at(first) == DSBPN_OFFSETSTOP {
        if stopped {
            fire(first);
        }
        first += 1;
    }
    if first == n {
        return;
    }
    let mut left = first;
    let mut right = n - 1;
    while left != right {
        let check = left + (right - left) / 2;
        if at(check) < pos {
            left = check + 1;
        } else if at(check) > pos {
            right = check;
        } else {
            left = check;
            break;
        }
    }
    let end = u64::from(pos) + u64::from(len);
    if at(left) >= pos {
        for i in left..n {
            if u64::from(at(i)) >= end {
                break;
            }
            fire(i);
        }
    }
    if end > u64::from(buflen) && buflen > 0 {
        let wrapped = (end % u64::from(buflen)) as u32;
        for i in first..left {
            if at(i) >= wrapped {
                break;
            }
            fire(i);
        }
    }
}

/// Wine's notification order: DSBPN_OFFSETSTOP first, then by offset.
pub fn sort_notifies<T>(v: &mut [(u32, T)]) {
    v.sort_by(
        |a, b| match (a.0 == DSBPN_OFFSETSTOP, b.0 == DSBPN_OFFSETSTOP) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.0.cmp(&b.0),
        },
    );
}

/// The resampling step (32.32 source frames per device frame) for a buffer at `freq` on a device
/// at `device_rate`, rounded up: Wine resamples with the exact ratio, so a buffer of N frames ends in
/// the pass where the device frames reach N * rate / freq. A truncated step falls a fraction of a
/// frame short there and ends one pass late (Wine's dsound test: a notification at the buffer's
/// last frames fired while GetStatus still said playing). Rounded up, the position equals the
/// exact ratio's for the first 2^32 / rate device frames (over 24 hours at 48 kHz) at least.
#[must_use]
pub fn resample_step(freq: u32, device_rate: u32) -> u64 {
    if device_rate == 0 {
        return 1 << 32;
    }
    (u128::from(freq) << 32).div_ceil(u128::from(device_rate)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FZ2 fuzz find: the device format of a primary format the app set (PCM, 2 channels of
    /// 40000 bits, any rate) overflowed u16 and u32; Wine's int arithmetic gives 10000 and wraps
    /// the byte rate.
    #[test]
    fn fz2_wfx_ext_wide_primary_format() {
        let v = wfx_ext(2, u32::MAX, 40000, 40000, 0, SUBTYPE_PCM);
        // SAFETY: a 40-byte WAVEFORMATEXTENSIBLE.
        let w = unsafe { Wfx::read(v.as_ptr()) };
        assert_eq!(w.block, 10000);
        assert_eq!(w.avg, u32::MAX.wrapping_mul(10000));
        assert_eq!(
            wfx_ext(2, 44100, 16, 16, 3, SUBTYPE_PCM)[12..14],
            4u16.to_le_bytes()
        );
    }

    /// Wine's dsound.c:1786: the device position maps to the exact source
    /// position, so a non-looping 0.5 s buffer at 44.1 kHz on a 48 kHz device ends in the pass that
    /// reaches 24000 device frames (the truncated step left it at frame 22049 of 22050).
    #[test]
    fn resample_step_tracks_the_exact_ratio() {
        assert_eq!((24_000 * resample_step(44_100, 48_000)) >> 32, 22_050);
        assert_eq!(
            (24_000 * vmmate_dsmix::step_for(44_100, 48_000)) >> 32,
            22_049,
            "the old step"
        );
        for (freq, rate) in [
            (44_100u64, 48_000u64),
            (22_050, 48_000),
            (11_025, 44_100),
            (8_000, 44_100),
            (96_000, 48_000),
            (48_000, 48_000),
            (100, 192_000),
            (200_000, 8_000),
        ] {
            let step = resample_step(freq as u32, rate as u32);
            for f in (0..3 * rate).chain([1 << 20, (1 << 24) + 7]) {
                assert_eq!((f * step) >> 32, f * freq / rate, "{freq} {rate} {f}");
            }
        }
        assert_eq!(resample_step(44_100, 0), 1 << 32);
    }

    /// The effects run on the voice as mixed (float, the device's channels and
    /// rate), and the DMO media type says so, with the sample size of one frame.
    #[test]
    fn fx_stream_type_describes_the_mixed_stream() {
        let (w, size) = fx_stream_format(2, 48_000);
        assert_eq!(size, 8);
        assert_eq!(u16::from_le_bytes([w[0], w[1]]), WAVE_FORMAT_IEEE_FLOAT);
        assert_eq!(u16::from_le_bytes([w[2], w[3]]), 2);
        assert_eq!(u32::from_le_bytes([w[4], w[5], w[6], w[7]]), 48_000);
        assert_eq!(u32::from_le_bytes([w[8], w[9], w[10], w[11]]), 384_000);
        assert_eq!(u16::from_le_bytes([w[12], w[13]]), 8);
        assert_eq!(u16::from_le_bytes([w[14], w[15]]), 32);
        assert_eq!(
            u16::from_le_bytes([w[16], w[17]]),
            0,
            "a WAVEFORMATEX has no extra bytes"
        );
        assert_eq!(
            fx_stream_format(1, 44_100).1,
            4,
            "mono: 4 bytes, not 4 * 1 / 8 = 0"
        );
    }

    #[test]
    fn volpan_round_trip() {
        let mut v = VolPan {
            vol: -600,
            pan: 0,
            ..VolPan::default()
        };
        v.recalc();
        assert_eq!(v.amp[0], 32767);
        assert_eq!(v.amp[1], 32767);
        v.pan = 600;
        v.recalc();
        assert!(v.amp[0] < v.amp[1]);
        let mut w = VolPan {
            amp: v.amp,
            ..VolPan::default()
        };
        w.from_amp();
        assert!((w.vol + 600).abs() <= 1, "{w:?}");
        assert!((w.pan - 600).abs() <= 1, "{w:?}");
    }

    #[test]
    fn maps_and_gains() {
        let m = channel_map(1, 2);
        assert_eq!((m[0][0], m[1][0]), (1.0, 1.0));
        let m = channel_map(6, 2);
        assert_eq!((m[0][2], m[1][2], m[0][3]), (0.7, 0.7, 0.0));
        let mut vp = VolPan::default();
        vp.recalc();
        let (g, aud) = gains(0, &vp, 2, 2);
        assert!(aud);
        assert_eq!((g[0], g[MAX_CH + 1], g[1]), (1.0, 1.0, 0.0));
        vp.vol = -10000;
        vp.recalc();
        let (_, aud) = gains(DSBCAPS_CTRLVOLUME, &vp, 2, 2);
        assert!(!aud, "-100 dB is 0 in 16.16");
    }

    #[test]
    fn events() {
        let n = [DSBPN_OFFSETSTOP, 0, 100, 200, 300];
        let mut out = vec![];
        check_events(&n, 50, 200, 400, false, &mut out);
        assert_eq!(out, [2, 3]);
        out.clear();
        check_events(&n, 250, 200, 400, false, &mut out);
        assert_eq!(out, [4, 1]);
        out.clear();
        check_events(&n, 0, 0, 400, true, &mut out);
        assert_eq!(out, [0]);
        let mut s = vec![(300u32, 'a'), (DSBPN_OFFSETSTOP, 'b'), (5, 'c')];
        sort_notifies(&mut s);
        assert_eq!(s.iter().map(|x| x.1).collect::<String>(), "bca");
    }

    #[test]
    fn three_d_basics() {
        let sp = Speakers::parse(speaker_combined(DSSPEAKER_STEREO, DSSPEAKER_GEOMETRY_WIDE));
        let l = Listener::default();
        let mut b = Buffer3d::default();
        // at the listener: full volume, centred
        let r = calc_3d(&b, 0, 22050, DSBCAPS_CTRL3D, &l, &sp, 2, VolPan::default());
        assert_eq!(r.volpan.vol, 0);
        assert_eq!(r.freq, Some(22050));
        // 10 units to the right: -20 dB, louder on the right
        b.position = Vec3::new(10.0, 0.0, 0.0);
        let r = calc_3d(&b, 0, 22050, DSBCAPS_CTRL3D, &l, &sp, 2, VolPan::default());
        assert_eq!(r.volpan.vol, -2000);
        assert!(r.volpan.amp[1] > r.volpan.amp[0]);
    }

    #[test]
    fn format_checks() {
        let w = Wfx {
            tag: WAVE_FORMAT_PCM,
            channels: 2,
            rate: 22050,
            avg: 88200,
            block: 4,
            bits: 16,
            cb: 0,
            valid_bits: 0,
            mask: 0,
            sub: [0; 16],
        };
        assert_eq!(check_secondary(&w, 0, true), DS_OK);
        assert_eq!(
            check_secondary(&w, DSBCAPS_CTRL3D, true),
            DSERR_INVALIDPARAM
        );
        assert_eq!(check_secondary(&w, DSBCAPS_CTRL3D, false), DS_OK);
        assert_eq!(
            check_secondary(&Wfx { block: 3, ..w }, 0, false),
            DSERR_INVALIDPARAM
        );
        assert_eq!(check_secondary(&Wfx { tag: 2, ..w }, 0, false), E_NOTIMPL);
        assert_eq!(w.kind(), KIND_S16);
        let ext = wfx_ext(2, 48000, 32, 32, 3, SUBTYPE_FLOAT);
        // SAFETY: a 40-byte WAVEFORMATEXTENSIBLE.
        let e = unsafe { Wfx::read(ext.as_ptr()) };
        assert!(e.is_float());
        assert_eq!(e.kind(), KIND_F32);
        // SAFETY: as above.
        assert_eq!(unsafe { copy_format(ext.as_ptr()) }.len(), 40);
    }

    #[test]
    fn classic_timing_is_wines_formula() {
        // 20.7 ms answered by GetStreamLatency at 48 kHz: 3 x 992 frames, 62 ms ahead
        assert_eq!(
            classic_timing(48000, 206_667, 3840),
            MixTiming {
                frag_frames: 992,
                ac_frames: 2976,
                sleep_ms: 52
            }
        );
        // the client's buffer bounds it
        assert_eq!(classic_timing(48000, 206_667, 2000).ac_frames, 2000);
        // a short latency keeps Wine's 5 ms wait
        assert_eq!(classic_timing(48000, 20_000, 3840).sleep_ms, 5);
    }

    #[test]
    fn lowlat_timing_mixes_two_periods_ahead() {
        for (rate, frames) in [(48000, 240), (44100, 220), (96000, 480), (8000, 40)] {
            assert_eq!(lowlat_period_frames(rate), frames);
            let t = lowlat_timing(rate, frames, 3 * frames);
            assert_eq!(t.frag_frames, frames);
            assert_eq!(t.ac_frames, 2 * frames);
            assert_eq!(t.sleep_ms, 12);
            // the 10 ms write lead (rate / 100) stays at or ahead of the mix
            assert!(t.ac_frames <= rate / 100);
        }
        assert_eq!(lowlat_timing(48000, 240, 300).ac_frames, 300);
        assert_eq!(lowlat_timing(48000, 240, 300).frag_frames, 240);
        assert_eq!(lowlat_period_frames(0), 1);
    }

    #[test]
    fn lowlat_timing_follows_the_ring_the_driver_gave() {
        // D = 1024 frames: the driver's ring is a period and 2 D; a period and D ahead, and the
        // refill of one wake covers a whole pass
        let t = lowlat_timing(48000, 240, 240 + 2 * 1024);
        assert_eq!(t.ac_frames, 240 + 1024);
        assert_eq!(t.frag_frames, 1024);
        assert!(3 * t.frag_frames >= 240 + 2 * 1024);
        assert_eq!(t.sleep_ms, 55);
    }

    #[test]
    fn the_mixer_runs_further_ahead_only_when_starved() {
        // room left, or nothing queued yet (before the first mix): no change
        assert_eq!(grow_ahead(480, 240, 720, 480, 240), 480);
        assert_eq!(grow_ahead(480, 240, 720, 0, 0), 480);
        // drained: one fragment more, up to the ring
        assert_eq!(grow_ahead(480, 240, 720, 480, 0), 720);
        assert_eq!(grow_ahead(720, 240, 720, 720, 0), 720);
        assert_eq!(grow_ahead(600, 240, 720, 600, 0), 720);
        // the classic path never grows
        assert_eq!(grow_ahead(480, 240, 0, 480, 0), 480);
    }

    /// (pad at each wake, passes): what the mixer runs ahead after them, from 480 frames grown to
    /// 960 (fragment 240, base 480, ring 960)
    #[test]
    fn the_mixer_comes_back_down_after_a_stable_period() {
        let run = |steps: &[(u32, u32)]| {
            let (mut ac, mut t) = (960u32, AheadTrack::default());
            for &(pad, n) in steps {
                for _ in 0..n {
                    ac = adapt_ahead(ac, 240, 480, 960, ac, pad, &mut t);
                }
            }
            ac
        };
        let s = SHRINK_AFTER;
        let table: &[(&[(u32, u32)], u32)] = &[
            // not stable for long enough yet
            (&[(600, s - 1)], 960),
            // a stable period with room to spare: one fragment less, then another, then the base
            (&[(600, s)], 720),
            (&[(600, 2 * s)], 480),
            (&[(600, 5 * s)], 480),
            // the ring came within two fragments of empty: running less ahead leaves no margin
            (&[(240, s)], 960),
            (&[(480, s)], 960),
            (&[(600, s - 1), (200, 1)], 960),
            (&[(600, s - 1), (400, 1)], 960),
            // a drain restarts the count (and grows, already at the ring)
            (&[(600, s - 1), (0, 1), (600, s - 1)], 960),
            // a drain after a shrink grows back one fragment
            (&[(600, s), (0, 1)], 960),
            // and the next shrink waits twice as long, then four times
            (&[(600, s), (0, 1), (600, s)], 960),
            (&[(600, s), (0, 1), (600, 2 * s)], 720),
            (&[(600, s), (0, 1), (600, 2 * s), (0, 1), (600, 3 * s)], 960),
            (&[(600, s), (0, 1), (600, 2 * s), (0, 1), (600, 4 * s)], 720),
            // a drain with no shrink before it does not slow shrinking down
            (&[(600, s - 1), (0, 1), (600, s)], 720),
        ];
        for (i, (steps, want)) in table.iter().enumerate() {
            assert_eq!(run(steps), *want, "row {i}");
        }
        // the classic path and a client not yet fed never change
        let mut t = AheadTrack::default();
        for _ in 0..2 * s {
            assert_eq!(adapt_ahead(960, 240, 480, 0, 960, 600, &mut t), 960);
            assert_eq!(adapt_ahead(960, 240, 480, 960, 0, 600, &mut t), 960);
        }
        assert_eq!(t, AheadTrack::default());
        // shrink, drain, again and again: the wait doubles to its cap in 6 dropouts, and after the
        // cap the dropouts are SHRINK_AFTER_MAX passes apart
        let (mut ac, mut t) = (960u32, AheadTrack::default());
        let (mut drains, mut passes) = (0u32, 0u32);
        while t.need < SHRINK_AFTER_MAX || drains < 8 {
            let before = ac;
            ac = adapt_ahead(
                ac,
                240,
                480,
                960,
                ac,
                if ac < 960 { 0 } else { 600 },
                &mut t,
            );
            drains += u32::from(before < 960);
            passes += 1;
            if drains == 6 {
                assert_eq!(t.need, SHRINK_AFTER_MAX);
            }
        }
        assert_eq!(t.need, SHRINK_AFTER_MAX);
        // 8 dropouts: one each after 1, 2, 4 ... 64 x SHRINK_AFTER passes, then one cap more
        assert_eq!(
            passes,
            (1 + 2 + 4 + 8 + 16 + 32 + 64 + 64) * SHRINK_AFTER + 8
        );
    }

    /// A one-shot buffer of 1000 bytes played 300 bytes a pass: the third pass leaves 100, less
    /// than a pass, so its notifications stop at 700; the pass that ends the buffer fires the rest
    /// with the stop's, and a Stop before that fires what was played of the tail (com.rs b_stop).
    #[test]
    fn a_one_shot_tail_waits_for_the_pass_that_ends_it() {
        let offs = [DSBPN_OFFSETSTOP, 650, 950, 996];
        let fired = |pos, len, stopped| {
            let mut v = Vec::new();
            notify_events(
                offs.len(),
                |j| offs[j],
                pos,
                len,
                1000,
                stopped,
                |j| v.push(offs[j]),
            );
            v
        };
        assert_eq!(notify_hold(0, 300, 300, 1000), None);
        assert_eq!(notify_hold(300, 600, 300, 1000), None);
        let hold = notify_hold(600, 900, 300, 1000).unwrap();
        assert_eq!(hold, 700);
        assert_eq!(fired(600, hold - 600, false), [650]);
        assert_eq!(fired(hold, 1000 - hold, true), [DSBPN_OFFSETSTOP, 950, 996]);
        assert_eq!(fired(hold, 960 - hold, false), [950]);
        // a pass shorter than what is left holds nothing; a wrapped range never holds
        assert_eq!(notify_hold(600, 650, 50, 1000), None);
        assert_eq!(notify_hold(900, 100, 200, 1000), None);
    }

    #[test]
    fn notify_events_matches_check_events() {
        let n = [DSBPN_OFFSETSTOP, 0, 100, 200, 300];
        for (pos, len, stopped) in [
            (50, 200, false),
            (250, 200, false),
            (0, 0, true),
            (399, 1, true),
        ] {
            let mut a = Vec::new();
            check_events(&n, pos, len, 400, stopped, &mut a);
            let mut b = Vec::new();
            notify_events(n.len(), |k| n[k], pos, len, 400, stopped, |i| b.push(i));
            assert_eq!(a, b);
        }
    }
}
