//! A disc's table of contents and what positions and play ranges mean on it. Positions are
//! absolute frames from the start of the disc: the first track starts after the 2 second
//! lead-in (frame 150, "00:02:00"), and the lead-out follows the last track.

use crate::msf::FPS;
use std::path::PathBuf;

/// The lead-in before the first track (frames).
pub const LEAD_IN: u32 = 2 * FPS;
/// MCI CD audio allows at most 99 tracks (MAXIMUM_NUMBER_TRACKS).
pub const MAX_TRACKS: usize = 99;

/// How a track's audio is stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileKind {
    /// Raw CD audio (16-bit stereo little-endian, 44,100 Hz) from this byte offset of the file.
    Raw { byte_offset: u64 },
    /// A RIFF WAVE file (PCM).
    Wav,
    /// An Ogg Vorbis file.
    Ogg,
}

/// What a track holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Media {
    /// A data track (the game's files): it never plays.
    Data,
    /// Audio from a file, starting `start` frames into its decoded stream.
    Audio {
        file: PathBuf,
        kind: FileKind,
        start: u64,
        /// Frames of this track the file holds from `start` on; the rest of the track (a gap
        /// that is not in the file: PREGAP, the next file's lead-in) plays as silence.
        held: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    /// Absolute start frame.
    pub start: u32,
    /// Frames up to the next track's start (or the lead-out).
    pub frames: u32,
    pub media: Media,
}

impl Track {
    pub fn audio(&self) -> bool {
        matches!(self.media, Media::Audio { .. })
    }
}

/// One stretch of a play range inside one audio track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    /// Index into `Disc::tracks`.
    pub track: usize,
    /// Absolute frame the stretch starts at.
    pub at: u32,
    /// Frames to play.
    pub frames: u32,
    /// Frames into the track's file stream where it starts.
    pub file_frame: u64,
    /// Of `frames`, how many come from the file (the rest is silence).
    pub audible: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Disc {
    pub tracks: Vec<Track>,
    pub leadout: u32,
}

impl Disc {
    /// A disc from consecutive tracks, each given as (frames, media), starting at the lead-in.
    /// None when there is no track, too many, a track of no frames, or the disc would not fit
    /// the 32-bit frame count.
    pub fn from_lengths(tracks: Vec<(u32, Media)>) -> Option<Disc> {
        if tracks.is_empty() || tracks.len() > MAX_TRACKS {
            return None;
        }
        let mut at = LEAD_IN;
        let mut out = Vec::with_capacity(tracks.len());
        for (frames, media) in tracks {
            if frames == 0 {
                return None;
            }
            out.push(Track {
                start: at,
                frames,
                media,
            });
            // at most 255 minutes: every position must pack into MSF
            at = at.checked_add(frames).filter(|&a| a < 255 * 60 * FPS)?;
        }
        Some(Disc {
            tracks: out,
            leadout: at,
        })
    }

    pub fn count(&self) -> u32 {
        self.tracks.len() as u32
    }

    /// The first track's start (MCI "position start").
    pub fn first(&self) -> u32 {
        self.tracks[0].start
    }

    /// The last position a seek or play may name: one frame before the lead-out.
    pub fn last(&self) -> u32 {
        self.leadout - 1
    }

    /// Where "seek to start" goes: the first audio track (data tracks are skipped), or the end
    /// of a disc without audio.
    pub fn start_of_audio(&self) -> u32 {
        self.tracks
            .iter()
            .find(|t| t.audio())
            .map_or(self.last(), |t| t.start)
    }

    /// A track by its number (1-based).
    pub fn track(&self, n: u32) -> Option<&Track> {
        n.checked_sub(1).and_then(|i| self.tracks.get(i as usize))
    }

    /// A track's length as MCI reports it: up to the next track, and for the last track up to
    /// the last playable position (position + length is always a valid seek target).
    pub fn track_len(&self, n: u32) -> Option<u32> {
        let t = self.track(n)?;
        Some(if n == self.count() {
            t.frames - 1
        } else {
            t.frames
        })
    }

    /// The disc's length: from the first track's start to the lead-out.
    pub fn length(&self) -> u32 {
        self.leadout - self.first()
    }

    /// The number of the track a position is in (positions in the lead-in count as track 1).
    pub fn track_at(&self, pos: u32) -> u32 {
        let i = self.tracks.partition_point(|t| t.start <= pos);
        i.max(1) as u32
    }

    /// Whether a position is one a seek or play may name.
    pub fn valid(&self, pos: u32) -> bool {
        (self.first()..=self.last()).contains(&pos)
    }

    /// The audio stretches of the range [from, to): data tracks are left out.
    pub fn plan(&self, from: u32, to: u32) -> Vec<Segment> {
        let mut out = vec![];
        for (i, t) in self.tracks.iter().enumerate() {
            let Media::Audio { start, held, .. } = &t.media else {
                continue;
            };
            let a = from.max(t.start);
            let b = to.min(t.start + t.frames);
            if a < b {
                let into = u64::from(a - t.start);
                out.push(Segment {
                    track: i,
                    at: a,
                    frames: b - a,
                    file_frame: start + into,
                    audible: held.saturating_sub(into).min(u64::from(b - a)) as u32,
                });
            }
        }
        out
    }

    /// The disc's identity (the freedb disc id of its table of contents), what
    /// "info cdaudio identity" returns.
    pub fn id(&self) -> u32 {
        let digits = |mut n: u32| {
            let mut s = 0;
            while n > 0 {
                s += n % 10;
                n /= 10;
            }
            s
        };
        let sum: u32 = self.tracks.iter().map(|t| digits(t.start / FPS)).sum();
        let total = self.leadout / FPS - self.first() / FPS;
        (sum % 255) << 24 | (total & 0xffff) << 8 | self.count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio(start: u64) -> Media {
        Media::Audio {
            file: PathBuf::from("t.wav"),
            kind: FileKind::Wav,
            start,
            held: u64::MAX,
        }
    }

    fn mixed() -> Disc {
        // data 60 s, then audio 10 s and 20 s
        Disc::from_lengths(vec![(4500, Media::Data), (750, audio(0)), (1500, audio(0))]).unwrap()
    }

    #[test]
    fn toc() {
        let d = mixed();
        assert_eq!(d.first(), 150);
        assert_eq!(d.tracks[1].start, 4650);
        assert_eq!(d.tracks[2].start, 5400);
        assert_eq!(d.leadout, 6900);
        assert_eq!(d.last(), 6899);
        assert_eq!(d.track_len(1), Some(4500));
        assert_eq!(d.track_len(3), Some(1499));
        assert_eq!(d.track_len(4), None);
        assert_eq!(d.track_len(0), None);
        // position + length of the last track is the last valid position
        assert!(d.valid(d.tracks[2].start + d.track_len(3).unwrap()));
        assert!(!d.valid(d.leadout));
        assert!(!d.valid(149));
        assert_eq!(d.start_of_audio(), 4650);
        assert_eq!(d.length(), 6750);
    }

    #[test]
    fn track_at() {
        let d = mixed();
        assert_eq!(d.track_at(0), 1);
        assert_eq!(d.track_at(150), 1);
        assert_eq!(d.track_at(4649), 1);
        assert_eq!(d.track_at(4650), 2);
        assert_eq!(d.track_at(6899), 3);
    }

    #[test]
    fn plan_skips_data() {
        let d = mixed();
        assert!(d.plan(150, 4650).is_empty());
        let p = d.plan(150, 6899);
        assert_eq!(p.len(), 2);
        assert_eq!(
            (
                p[0].track,
                p[0].at,
                p[0].frames,
                p[0].file_frame,
                p[0].audible
            ),
            (1, 4650, 750, 0, 750)
        );
        assert_eq!((p[1].track, p[1].at, p[1].frames), (2, 5400, 1499));
        let p = d.plan(4700, 4721);
        assert_eq!(
            p,
            vec![Segment {
                track: 1,
                at: 4700,
                frames: 21,
                file_frame: 50,
                audible: 21
            }]
        );
        // a track whose file holds only part of it: the rest is silence
        let d = Disc::from_lengths(vec![(
            300,
            Media::Audio {
                file: PathBuf::from("t.bin"),
                kind: FileKind::Raw { byte_offset: 0 },
                start: 0,
                held: 150,
            },
        )])
        .unwrap();
        assert_eq!(d.plan(150, 449)[0].audible, 150);
        assert_eq!(d.plan(250, 449)[0].audible, 50);
        assert_eq!(d.plan(350, 449)[0].audible, 0);
        assert!(d.plan(5000, 5000).is_empty());
    }

    #[test]
    fn limits() {
        assert!(Disc::from_lengths(vec![]).is_none());
        assert!(Disc::from_lengths(vec![(0, Media::Data)]).is_none());
        assert!(Disc::from_lengths((0..100).map(|_| (75, Media::Data)).collect()).is_none());
        assert!(Disc::from_lengths(vec![(u32::MAX, Media::Data)]).is_none());
        assert!(Disc::from_lengths((0..99).map(|_| (75, Media::Data)).collect()).is_some());
    }

    #[test]
    fn identity_is_stable() {
        let d = mixed();
        assert_eq!(d.id() & 0xff, 3);
        assert_eq!(d.id(), mixed().id());
    }
}
