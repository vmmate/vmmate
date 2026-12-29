//! GR1 gamma ramps (docs/designs/gamma-ramps.md), the platform-independent part: which ramp
//! a Present is shown through, DXGI's float gamma control converted as Wine's dxgi does, the
//! capabilities Wine reports, and the output ownership rules Windows follows (Wine's dxgi
//! test_output_ownership). `VMMATE_GAMMA=1` turns the family on; off, every method keeps its
//! old answer. The front stores ramps; the executor applies them (`Ext::GammaRamp`).

pub use vmmate_gpucmd::cmd::gamma::ENTRIES;

/// D3DGAMMARAMP's layout: red, green, blue x 256.
pub type Ramp = [u16; ENTRIES];

/// `VMMATE_GAMMA` (on unless `=0`; read once).
pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| vmmate_switches::GAMMA.on())
}

/// The ramp that changes nothing (entry i of each channel = i * 257).
pub fn identity() -> Ramp {
    let mut r = [0u16; ENTRIES];
    for (i, v) in r.iter_mut().enumerate() {
        *v = (i % 256) as u16 * 257;
    }
    r
}

/// Whether `r` changes no 8-bit value: every entry rounds to its own index (`(v + 128) / 257
/// == i`), so a "neutral" ramp built as i * 257 - 1, or from floats, costs no pass.
pub fn is_identity(r: &Ramp) -> bool {
    r.iter()
        .enumerate()
        .all(|(i, &v)| (u32::from(v) + 128) / 257 == (i % 256) as u32)
}

/// The ramp a Present is shown through: the stored one while its swap chain is fullscreen
/// and it is not the identity (D3DCAPS2_FULLSCREENGAMMA; DXGI's gamma control is valid only
/// in fullscreen); None shows the image unchanged.
pub fn applied(stored: Option<&Ramp>, fullscreen: bool) -> Option<&Ramp> {
    stored.filter(|r| fullscreen && !is_identity(r))
}

/// One DXGI control point as Wine's dxgi `uint16_from_float`: clamped to 0..=1, then
/// rounded (NaN reads as 0).
pub fn u16_from_float(f: f32) -> u16 {
    let v = f * 65535.0;
    if v.is_nan() || v < 0.0 {
        return 0;
    }
    (v.min(65535.0) + 0.5) as u16
}

/// A DXGI gamma curve (control points of red, green, blue) as a ramp: the first 256
/// points, at positions i / 255 ([`CONTROL_POINTS`]). Scale and offset are not supported
/// (`ScaleAndOffsetSupported` FALSE, as Wine), so they do not change the ramp.
pub fn ramp_from_curve(curve: &[[f32; 3]]) -> Ramp {
    let mut r = [0u16; ENTRIES];
    for (i, p) in curve.iter().take(256).enumerate() {
        r[i] = u16_from_float(p[0]);
        r[256 + i] = u16_from_float(p[1]);
        r[512 + i] = u16_from_float(p[2]);
    }
    r
}

/// DXGI_GAMMA_CONTROL_CAPABILITIES' numbers (Wine's dxgi): 256 control points.
pub const CONTROL_POINTS: u32 = 256;
pub const MIN_CONVERTED: f32 = 0.0;
pub const MAX_CONVERTED: f32 = 1.0;

/// Position of control point `i` (i / 255: strictly increasing, 0 to 1).
pub fn control_point(i: u32) -> f32 {
    i as f32 / 255.0
}

/// IDXGIOutput::TakeOwnership's refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// No device (DXGI_ERROR_INVALID_CALL).
    NoDevice,
    /// Shared ownership of an output that is owned (E_INVALIDARG).
    Owned,
    /// Shared ownership of an output nobody owns (DXGI_ERROR_NOT_CURRENTLY_AVAILABLE).
    NotAvailable,
}

/// The output's ownership and gamma state (one output: VMMate's virtual display). Windows'
/// rules from Wine's test_output_ownership, D3D10/11 path: `exclusive` TRUE always takes
/// it; FALSE is refused (E_INVALIDARG while owned, else NOT_CURRENTLY_AVAILABLE: the flag
/// behaves opposite to its documentation). A swap chain entering fullscreen owns it; the
/// last one leaving fullscreen, and ReleaseOwnership, give it up, and leaving fullscreen
/// also drops the gamma control (Windows restores the output's ramp).
#[derive(Default)]
pub struct Output {
    owned: bool,
    /// Swap chains fullscreen on the output now.
    fullscreen: u32,
    /// SetGammaControl's ramp (None: never set since the output last left fullscreen).
    pub ramp: Option<Box<Ramp>>,
}

impl Output {
    pub fn take(&mut self, device: bool, exclusive: bool) -> Result<(), Refused> {
        if !device {
            return Err(Refused::NoDevice);
        }
        if exclusive {
            self.owned = true;
            return Ok(());
        }
        Err(if self.owned {
            Refused::Owned
        } else {
            Refused::NotAvailable
        })
    }

    pub fn release(&mut self) {
        self.owned = false;
    }

    /// A swap chain entered (`true`) or left fullscreen.
    pub fn fullscreen(&mut self, on: bool) {
        if on {
            self.fullscreen = self.fullscreen.saturating_add(1);
            self.owned = true;
            return;
        }
        self.fullscreen = self.fullscreen.saturating_sub(1);
        if self.fullscreen == 0 {
            self.owned = false;
            self.ramp = None;
        }
    }

    /// Whether a fullscreen swap chain is on the output (gamma control is valid).
    pub fn in_fullscreen(&self) -> bool {
        self.fullscreen > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_not_applied() {
        let id = identity();
        assert_eq!(id[255], 65535);
        assert_eq!(id[256], 0);
        assert_eq!(id[767], 65535);
        assert_eq!(applied(Some(&id), true), None);
        let near: Ramp = std::array::from_fn(|i| ((i % 256) as u16 * 257).saturating_sub(1));
        assert!(is_identity(&near));
        assert_eq!(applied(Some(&near), true), None);
        let curve: Vec<[f32; 3]> = (0..256u32).map(|i| [i as f32 / 255.0; 3]).collect();
        assert!(is_identity(&ramp_from_curve(&curve)));
        let mut off_by_one = id;
        off_by_one[300] = (300 - 256 + 1) * 257;
        assert!(!is_identity(&off_by_one));
        let mut inv = id;
        inv.reverse();
        assert_eq!(applied(Some(&inv), true), Some(&inv));
        assert_eq!(applied(Some(&inv), false), None);
        assert_eq!(applied(None, true), None);
    }

    /// Wine's uint16_from_float: clamp, then + 0.5; DXGI's identity curve gives D3D9's.
    #[test]
    fn float_points_convert_as_wine() {
        assert_eq!(u16_from_float(-1.0), 0);
        assert_eq!(u16_from_float(0.0), 0);
        assert_eq!(u16_from_float(1.0), 65535);
        assert_eq!(u16_from_float(7.5), 65535);
        assert_eq!(u16_from_float(f32::NAN), 0);
        assert_eq!(u16_from_float(f32::INFINITY), 65535);
        assert_eq!(u16_from_float(f32::NEG_INFINITY), 0);
        assert_eq!(u16_from_float(0.5), 32768);
        let curve: Vec<[f32; 3]> = (0..1025u32).map(|i| [control_point(i); 3]).collect();
        assert_eq!(ramp_from_curve(&curve), identity());
        let half: Vec<[f32; 3]> = (0..256u32)
            .map(|i| [control_point(i) * 0.5, 0.0, 1.0])
            .collect();
        let r = ramp_from_curve(&half);
        assert_eq!((r[255], r[256 + 9], r[512]), (32768, 0, 65535));
        assert_eq!(ramp_from_curve(&[]), [0; ENTRIES]);
    }

    /// test_gamma_control: control points strictly increasing, max above min.
    #[test]
    fn caps_match_wine() {
        const { assert!(MAX_CONVERTED > MIN_CONVERTED) };
        assert_eq!(control_point(0), 0.0);
        assert_eq!(control_point(CONTROL_POINTS - 1), 1.0);
        for i in 1..CONTROL_POINTS {
            assert!(control_point(i) > control_point(i - 1));
        }
    }

    /// test_output_ownership's D3D10/11 sequence, Windows' answers.
    #[test]
    fn ownership_follows_windows() {
        let mut o = Output::default();
        o.fullscreen(true);
        assert_eq!(o.take(false, false), Err(Refused::NoDevice));
        assert_eq!(o.take(false, true), Err(Refused::NoDevice));
        assert_eq!(o.take(true, false), Err(Refused::Owned));
        assert_eq!(o.take(true, true), Ok(()));
        o.release();
        assert_eq!(o.take(true, false), Err(Refused::NotAvailable));
        o.release();
        assert_eq!(o.take(true, true), Ok(()));
        assert_eq!(o.take(true, false), Err(Refused::Owned));
        o.release();
        o.fullscreen(false);
        assert!(!o.in_fullscreen());
        assert_eq!(o.take(true, false), Err(Refused::NotAvailable));
        assert_eq!(o.take(true, true), Ok(()));
        o.release();
        assert_eq!(o.take(true, false), Err(Refused::NotAvailable));
    }

    /// The fuzz target's properties on seeded inputs (the i686 run under wine32 of the
    /// pregate covers the 32-bit side): any float bit pattern converts within 0..=65535,
    /// clamped and monotonic in the value; any operation sequence keeps the control only
    /// while a swap chain is fullscreen.
    #[test]
    fn seeded_properties() {
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..20_000 {
            let f = f32::from_bits(next() as u32);
            let v = u16_from_float(f);
            if f.is_nan() || f <= 0.0 {
                assert_eq!(v, 0, "{f}");
            } else if f >= 1.0 {
                assert_eq!(v, 65535, "{f}");
            } else {
                assert!(u16_from_float(f * 0.5) <= v, "{f}");
            }
        }
        let mut o = Output::default();
        for _ in 0..20_000 {
            let b = next();
            match b % 5 {
                0 => {
                    let _ = o.take(b & 8 != 0, b & 16 != 0);
                }
                1 => o.release(),
                2 => o.fullscreen(true),
                3 => o.fullscreen(false),
                _ if o.in_fullscreen() => o.ramp = Some(Box::new(identity())),
                _ => {}
            }
            assert!(o.in_fullscreen() || o.ramp.is_none());
        }
    }

    /// The control lives while any swap chain is fullscreen and goes with the last one.
    #[test]
    fn leaving_fullscreen_drops_the_control() {
        let mut o = Output::default();
        o.fullscreen(true);
        o.fullscreen(true);
        o.ramp = Some(Box::new(identity()));
        o.fullscreen(false);
        assert!(o.in_fullscreen() && o.ramp.is_some());
        o.fullscreen(false);
        assert!(!o.in_fullscreen() && o.ramp.is_none());
        o.fullscreen(false);
        assert!(!o.in_fullscreen());
    }
}
