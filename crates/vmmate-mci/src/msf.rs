//! CD time: positions and lengths in frames (sectors) of 1/75 s, and the packed forms the MCI
//! time formats use (MCI_MAKE_MSF: minute in the low byte, then second, then frame; MCI_MAKE_TMSF:
//! track, minute, second, frame from the low byte up).

/// Frames (sectors) per second of CD audio.
pub const FPS: u32 = 75;
/// PCM samples per frame (44,100 Hz / 75).
pub const SAMPLES_PER_FRAME: u32 = 588;
/// Bytes of 16-bit stereo PCM per frame (a raw audio sector).
pub const BYTES_PER_FRAME: u32 = 2352;

/// MCI time formats a CD audio device accepts (mmsystem.h MCI_FORMAT_*).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeFormat {
    Ms,
    Msf,
    Tmsf,
}

impl TimeFormat {
    pub const MILLISECONDS: u32 = 0;
    pub const MSF: u32 = 2;
    pub const TMSF: u32 = 10;

    pub fn from_mci(v: u32) -> Option<Self> {
        match v {
            Self::MILLISECONDS => Some(Self::Ms),
            Self::MSF => Some(Self::Msf),
            Self::TMSF => Some(Self::Tmsf),
            _ => None,
        }
    }

    pub fn mci(self) -> u32 {
        match self {
            Self::Ms => Self::MILLISECONDS,
            Self::Msf => Self::MSF,
            Self::Tmsf => Self::TMSF,
        }
    }
}

/// Packs a frame count as MCI MSF (minutes saturate at 255).
pub fn to_msf(frames: u32) -> u32 {
    let m = (frames / (60 * FPS)).min(255);
    let s = frames / FPS % 60;
    let f = frames % FPS;
    m | s << 8 | f << 16
}

/// Unpacks MCI MSF; None when a second or frame field is out of its range.
pub fn from_msf(v: u32) -> Option<u32> {
    let (m, s, f) = (v & 0xff, v >> 8 & 0xff, v >> 16 & 0xff);
    if s >= 60 || f >= FPS || v >> 24 != 0 {
        return None;
    }
    Some((m * 60 + s) * FPS + f)
}

/// Packs a track and an offset into it (frames) as MCI TMSF.
pub fn to_tmsf(track: u32, offset: u32) -> u32 {
    (track & 0xff) | to_msf(offset) << 8 & 0xffff_ff00
}

/// Unpacks MCI TMSF into (track, offset frames); None when a field is out of range.
pub fn from_tmsf(v: u32) -> Option<(u32, u32)> {
    let (t, m, s, f) = (v & 0xff, v >> 8 & 0xff, v >> 16 & 0xff, v >> 24);
    if s >= 60 || f >= FPS {
        return None;
    }
    Some((t, (m * 60 + s) * FPS + f))
}

/// A position as milliseconds. Positions round up by a millisecond, so a position never reads
/// as earlier than the frame it is in (00:02:00 is 2001 ms, 00:02:33 is 2441 ms, as Windows'
/// CD audio device reports them).
pub fn pos_to_ms(frames: u32) -> u32 {
    (u64::from(frames) * 1000 / u64::from(FPS)) as u32 + 1
}

/// A length as milliseconds (rounded down).
pub fn len_to_ms(frames: u32) -> u32 {
    (u64::from(frames) * 1000 / u64::from(FPS)) as u32
}

/// Milliseconds as frames (rounded down: the frame the instant is in).
pub fn ms_to_frames(ms: u32) -> u32 {
    (u64::from(ms) * u64::from(FPS) / 1000) as u32
}

/// Parses "mm:ss:ff" (a CUE sheet's time) into frames.
pub fn parse_mmssff(s: &str) -> Option<u32> {
    let mut it = s.trim().split(':');
    let m: u32 = it.next()?.parse().ok()?;
    let sec: u32 = it.next()?.parse().ok()?;
    let f: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() || sec >= 60 || f >= FPS || m > 9999 {
        return None;
    }
    Some((m * 60 + sec) * FPS + f)
}

/// Samples at `rate` covering `frames` CD frames (rounded down).
pub fn frames_to_samples(frames: u64, rate: u32) -> u64 {
    frames * u64::from(rate) / u64::from(FPS)
}

/// CD frames covering `samples` at `rate` (rounded up: a partial frame still plays). `samples`
/// comes from the file (an Ogg page's granule position goes up to 2^63 - 1): a count that does not
/// fit is u64::MAX frames, which no disc holds.
pub fn samples_to_frames(samples: u64, rate: u32) -> u64 {
    if rate == 0 {
        return 0;
    }
    u64::try_from((u128::from(samples) * u128::from(FPS)).div_ceil(u128::from(rate)))
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FZ2 fuzz find: an Ogg page's granule position (up to 2^63 - 1) times 75 overflowed u64.
    #[test]
    fn fz2_samples_to_frames_huge_granule() {
        assert_eq!(
            samples_to_frames(i64::MAX as u64, 44100),
            15_686_006_865_399_279
        );
        assert_eq!(samples_to_frames(u64::MAX, 1), u64::MAX);
        assert_eq!(samples_to_frames(u64::MAX / 75, 75), u64::MAX / 75);
    }

    #[test]
    fn msf_round_trip() {
        for f in [0, 1, 74, 75, 150, 4499, 4500, 75 * 60 * 79 + 74] {
            assert_eq!(from_msf(to_msf(f)), Some(f));
        }
        assert_eq!(to_msf(150), 2 << 8);
        assert_eq!(from_msf(60 << 8), None);
        assert_eq!(from_msf(75 << 16), None);
    }

    #[test]
    fn tmsf_round_trip() {
        assert_eq!(to_tmsf(3, 0), 3);
        assert_eq!(from_tmsf(3 | 21 << 24), Some((3, 21)));
        assert_eq!(from_tmsf(to_tmsf(7, 4501)), Some((7, 4501)));
        assert_eq!(from_tmsf(1 | 60 << 16), None);
    }

    #[test]
    fn milliseconds() {
        assert_eq!(pos_to_ms(150), 2001);
        assert_eq!(pos_to_ms(183), 2441);
        assert_eq!(len_to_ms(75), 1000);
        assert_eq!(ms_to_frames(2001), 150);
        for f in [0, 1, 150, 183, 33333] {
            assert_eq!(ms_to_frames(pos_to_ms(f)), f);
        }
    }

    #[test]
    fn cue_times() {
        assert_eq!(parse_mmssff("00:02:00"), Some(150));
        assert_eq!(parse_mmssff("01:00:74"), Some(4574));
        assert_eq!(parse_mmssff("00:60:00"), None);
        assert_eq!(parse_mmssff("00:00:75"), None);
        assert_eq!(parse_mmssff("00:00"), None);
        assert_eq!(parse_mmssff("a:b:c"), None);
    }

    #[test]
    fn samples() {
        assert_eq!(samples_to_frames(588, 44100), 1);
        assert_eq!(samples_to_frames(589, 44100), 2);
        assert_eq!(frames_to_samples(75, 22050), 22050);
        assert_eq!(samples_to_frames(1, 0), 0);
    }
}
