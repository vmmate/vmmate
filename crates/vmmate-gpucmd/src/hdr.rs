//! HDR1 (docs/designs/hdr-edr.md): a swap chain's output colour state as it travels to the
//! executor ([`crate::Ext::HdrOutput`]), and the colour math both sides share: the SMPTE ST 2084
//! (PQ) transfer, the BT.709 <-> BT.2020 primaries, and the SEI byte forms of HDR10 metadata that
//! `CAEDRMetadata` takes. Portable: no Metal, tested on every host.

use crate::List;

/// The protocol minor that adds [`crate::Ext::HdrOutput`] (PLACEHOLDER, not
/// numbered yet).
pub const MINOR: u16 = 35;

/// Windows with a non-SDR state the executor keeps, and the recorder remembers as sent: one more
/// drops the oldest on both sides (a window gone without going back to SDR), as gamma's table.
pub const WINDOWS: usize = 64;

/// Words of [`Hdr10`] on the wire (DXGI_HDR_METADATA_HDR10's 28 bytes).
pub const META_WORDS: u32 = 7;

/// Windows' scRGB: (1, 1, 1) is 80 cd/m2 (IEC 61966-2-2; DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709).
pub const SCRGB_NITS: f32 = 80.0;
/// Apple's EDR reference: 1.0 is diffuse white of 100 cd/m2 (CAEDRMetadata.h).
pub const REFERENCE_WHITE_NITS: f32 = 100.0;
/// PQ's top: a PQ code of 1.0 is 10,000 cd/m2.
pub const PQ_MAX_NITS: f32 = 10_000.0;

/// How a window's Presents are encoded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Space {
    /// Display-referred sRGB-like values in 0..1 (DXGI's default `G22_NONE_P709`): today's path.
    #[default]
    Sdr,
    /// HDR10: SMPTE ST 2084 codes, BT.2020 primaries (`G2084_NONE_P2020`), in R10G10B10A2_UNORM.
    Pq,
    /// scRGB: linear light, BT.709 primaries, 1.0 = 80 nits, any sign and range
    /// (`G10_NONE_P709`), in R16G16B16A16_FLOAT.
    ScRgb,
}

impl Space {
    pub const fn wire(self) -> u32 {
        match self {
            Space::Sdr => 0,
            Space::Pq => 1,
            Space::ScRgb => 2,
        }
    }

    pub const fn from_wire(v: u32) -> Option<Space> {
        match v {
            0 => Some(Space::Sdr),
            1 => Some(Space::Pq),
            2 => Some(Space::ScRgb),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Space::Sdr => "sdr",
            Space::Pq => "pq",
            Space::ScRgb => "scrgb",
        }
    }
}

/// DXGI_HDR_METADATA_HDR10 (SetHDRMetaData): the mastering display's primaries and white point
/// in units of 0.00002, its luminance range (`max_mastering` in cd/m2, `min_mastering` in
/// 0.0001 cd/m2) and the content's light levels in cd/m2 (MaxCLL, MaxFALL).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Hdr10 {
    pub red: [u16; 2],
    pub green: [u16; 2],
    pub blue: [u16; 2],
    pub white: [u16; 2],
    pub max_mastering: u32,
    pub min_mastering: u32,
    pub max_cll: u16,
    pub max_fall: u16,
}

impl Hdr10 {
    /// The struct's size in bytes (`sizeof(DXGI_HDR_METADATA_HDR10)`).
    pub const BYTES: usize = 28;

    /// From the struct's bytes as an app hands them to SetHDRMetaData (little-endian, packed).
    pub fn from_bytes(b: &[u8; Self::BYTES]) -> Hdr10 {
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        Hdr10 {
            red: [u16_at(0), u16_at(2)],
            green: [u16_at(4), u16_at(6)],
            blue: [u16_at(8), u16_at(10)],
            white: [u16_at(12), u16_at(14)],
            max_mastering: u32_at(16),
            min_mastering: u32_at(20),
            max_cll: u16_at(24),
            max_fall: u16_at(26),
        }
    }

    /// The wire form: [`META_WORDS`] words.
    pub fn pack(&self) -> [u32; META_WORDS as usize] {
        let pair = |p: [u16; 2]| u32::from(p[0]) | (u32::from(p[1]) << 16);
        [
            pair(self.red),
            pair(self.green),
            pair(self.blue),
            pair(self.white),
            self.max_mastering,
            self.min_mastering,
            pair([self.max_cll, self.max_fall]),
        ]
    }

    /// The metadata in `words` (None unless exactly [`META_WORDS`]).
    pub fn unpack(words: &List<'_, u32>) -> Option<Hdr10> {
        if words.len() != META_WORDS as usize {
            return None;
        }
        let mut w = [0u32; META_WORDS as usize];
        for (d, v) in w.iter_mut().zip(words.iter()) {
            *d = v;
        }
        let pair = |v: u32| [v as u16, (v >> 16) as u16];
        let [max_cll, max_fall] = pair(w[6]);
        Some(Hdr10 {
            red: pair(w[0]),
            green: pair(w[1]),
            blue: pair(w[2]),
            white: pair(w[3]),
            max_mastering: w[4],
            min_mastering: w[5],
            max_cll,
            max_fall,
        })
    }

    /// Whether the values can describe a real mastering display and content:
    /// chromaticities within SEI's 0..=50000 (units of 0.00002), a peak of at most PQ's
    /// 10,000 cd/m2 with the minimum below it (0: unknown peak), and MaxFALL at most MaxCLL.
    /// Metadata that is not valid is dropped (the system's defaults apply), never passed on.
    pub fn valid(&self) -> bool {
        const XY_MAX: u16 = 50_000;
        [self.red, self.green, self.blue, self.white]
            .iter()
            .flatten()
            .all(|&v| v <= XY_MAX)
            && self.max_mastering <= PQ_MAX_NITS as u32
            && (self.max_mastering == 0
                || u64::from(self.min_mastering) < u64::from(self.max_mastering) * 10_000)
            && self.max_fall <= self.max_cll
    }

    /// The mastering display colour volume SEI message (ISO/IEC 23008-2 D.2.28), 24 big-endian
    /// bytes, as `+[CAEDRMetadata HDR10MetadataWithDisplayInfo:...]` takes it: primaries in the
    /// order green, blue, red (the HEVC convention), white point, then the luminances in
    /// 0.0001 cd/m2. None when the app gave no peak (0: unknown), so the system's defaults apply.
    pub fn sei_mdcv(&self) -> Option<[u8; 24]> {
        if self.max_mastering == 0 {
            return None;
        }
        let mut b = [0u8; 24];
        let xy = [self.green, self.blue, self.red, self.white];
        for (i, p) in xy.iter().enumerate() {
            b[4 * i..4 * i + 2].copy_from_slice(&p[0].to_be_bytes());
            b[4 * i + 2..4 * i + 4].copy_from_slice(&p[1].to_be_bytes());
        }
        let max = self.max_mastering.saturating_mul(10_000);
        b[16..20].copy_from_slice(&max.to_be_bytes());
        b[20..24].copy_from_slice(&self.min_mastering.to_be_bytes());
        Some(b)
    }

    /// The content light level SEI message (D.2.35), 4 big-endian bytes; None when both levels
    /// are 0 (unknown).
    pub fn sei_clli(&self) -> Option<[u8; 4]> {
        if self.max_cll == 0 && self.max_fall == 0 {
            return None;
        }
        let mut b = [0u8; 4];
        b[..2].copy_from_slice(&self.max_cll.to_be_bytes());
        b[2..].copy_from_slice(&self.max_fall.to_be_bytes());
        Some(b)
    }
}

/// A window's output state: its colour space and the metadata its swap chain last set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Output {
    pub space: Space,
    pub meta: Option<Hdr10>,
}

impl Output {
    /// Today's output: nothing to send or to keep.
    pub fn is_sdr(&self) -> bool {
        self.space == Space::Sdr
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spaces_round_trip_on_the_wire() {
        for s in [Space::Sdr, Space::Pq, Space::ScRgb] {
            assert_eq!(Space::from_wire(s.wire()), Some(s));
        }
        assert_eq!(Space::from_wire(3), None);
        assert_eq!(Space::from_wire(u32::MAX), None);
        assert_eq!(Space::default(), Space::Sdr);
    }

    fn sample() -> Hdr10 {
        // BT.2020 primaries, D65, 1000 / 0.0050 nits, MaxCLL 1000, MaxFALL 400
        Hdr10 {
            red: [35400, 14600],
            green: [8500, 39850],
            blue: [6550, 2300],
            white: [15635, 16450],
            max_mastering: 1000,
            min_mastering: 50,
            max_cll: 1000,
            max_fall: 400,
        }
    }

    #[test]
    fn metadata_packs_and_reads_the_dxgi_bytes() {
        let m = sample();
        let w = m.pack();
        assert_eq!(Hdr10::unpack(&List::Slice(&w)), Some(m));
        assert_eq!(Hdr10::unpack(&List::Slice(&w[..6])), None);
        assert_eq!(Hdr10::unpack(&List::Slice(&[0; 8])), None);
        let mut b = [0u8; Hdr10::BYTES];
        let mut at = 0;
        for v in [35400u16, 14600, 8500, 39850, 6550, 2300, 15635, 16450] {
            b[at..at + 2].copy_from_slice(&v.to_le_bytes());
            at += 2;
        }
        b[16..20].copy_from_slice(&1000u32.to_le_bytes());
        b[20..24].copy_from_slice(&50u32.to_le_bytes());
        b[24..26].copy_from_slice(&1000u16.to_le_bytes());
        b[26..28].copy_from_slice(&400u16.to_le_bytes());
        assert_eq!(Hdr10::from_bytes(&b), m);
    }

    #[test]
    fn metadata_out_of_range_is_not_valid() {
        let ok = Hdr10 {
            red: [35_400, 14_600],
            green: [8_500, 39_850],
            blue: [6_550, 2_300],
            white: [15_635, 16_450],
            max_mastering: 1_000,
            min_mastering: 50,
            max_cll: 1_000,
            max_fall: 400,
        };
        assert!(ok.valid());
        assert!(Hdr10::default().valid(), "all unknown");
        assert!(
            !Hdr10::from_bytes(&[0xFF; Hdr10::BYTES]).valid(),
            "all 0xFF"
        );
        for bad in [
            Hdr10 {
                red: [50_001, 0],
                ..ok
            },
            Hdr10 {
                white: [0, u16::MAX],
                ..ok
            },
            Hdr10 {
                max_mastering: 10_001,
                ..ok
            },
            Hdr10 {
                min_mastering: 10_000_000,
                ..ok
            },
            Hdr10 {
                max_fall: 1_001,
                ..ok
            },
            Hdr10 { max_cll: 0, ..ok },
        ] {
            assert!(!bad.valid(), "{bad:?}");
        }
        assert!(
            Hdr10 {
                max_mastering: 0,
                min_mastering: u32::MAX,
                ..ok
            }
            .valid(),
            "no peak: min unused"
        );
    }

    #[test]
    fn sei_bytes_are_big_endian_green_blue_red() {
        let m = sample();
        let d = m.sei_mdcv().unwrap();
        assert_eq!(&d[0..4], &[0x21, 0x34, 0x9B, 0xAA], "green 8500, 39850");
        assert_eq!(&d[4..8], &[0x19, 0x96, 0x08, 0xFC], "blue 6550, 2300");
        assert_eq!(&d[8..12], &[0x8A, 0x48, 0x39, 0x08], "red 35400, 14600");
        assert_eq!(&d[12..16], &[0x3D, 0x13, 0x40, 0x42], "white 15635, 16450");
        assert_eq!(
            &d[16..20],
            &10_000_000u32.to_be_bytes(),
            "1000 nits in 0.0001"
        );
        assert_eq!(&d[20..24], &50u32.to_be_bytes());
        assert_eq!(m.sei_clli(), Some([0x03, 0xE8, 0x01, 0x90]));
        let none = Hdr10 {
            max_mastering: 0,
            max_cll: 0,
            max_fall: 0,
            ..m
        };
        assert_eq!(none.sei_mdcv(), None, "no peak: system defaults");
        assert_eq!(none.sei_clli(), None);
        let huge = Hdr10 {
            max_mastering: u32::MAX,
            ..m
        };
        assert_eq!(
            &huge.sei_mdcv().unwrap()[16..20],
            &u32::MAX.to_be_bytes(),
            "saturates"
        );
    }
}
