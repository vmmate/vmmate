//! CUE sheets (a ripped disc: FILE, TRACK, INDEX, PREGAP, POSTGAP) into a table of contents.
//! Only what a disc's layout needs is read; CD-TEXT, REM, FLAGS, ISRC and CATALOG are ignored.

use crate::disc::{Disc, FileKind, MAX_TRACKS, Media};
use crate::msf::{BYTES_PER_FRAME, parse_mmssff};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    /// Raw sectors (BINARY, MOTOROLA is big-endian audio: not played).
    Binary,
    Wave,
    /// MP3, AIFF, MOTOROLA: its tracks are kept in the table of contents but do not play.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CueTrack {
    pub number: u32,
    pub file: usize,
    pub audio: bool,
    /// Bytes per sector in a BINARY file.
    pub sector: u32,
    /// INDEX 01 (frames into the file).
    pub index1: u32,
    pub pregap: u32,
    pub postgap: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sheet {
    pub files: Vec<(String, FileType)>,
    pub tracks: Vec<CueTrack>,
}

/// Splits a line into words; a double-quoted word may hold spaces.
fn words(line: &str) -> Vec<String> {
    let mut out = vec![];
    let mut it = line.trim().chars().peekable();
    while let Some(&c) = it.peek() {
        if c.is_whitespace() {
            it.next();
        } else if c == '"' {
            it.next();
            out.push(it.by_ref().take_while(|&c| c != '"').collect());
        } else {
            let mut w = String::new();
            while let Some(&c) = it.peek() {
                if c.is_whitespace() {
                    break;
                }
                w.push(c);
                it.next();
            }
            out.push(w);
        }
    }
    out
}

fn sector_size(mode: &str) -> Option<(bool, u32)> {
    Some(match mode.to_ascii_uppercase().as_str() {
        "AUDIO" => (true, BYTES_PER_FRAME),
        "MODE1/2048" => (false, 2048),
        "MODE1/2352" | "MODE2/2352" | "CDI/2352" => (false, 2352),
        "MODE2/2336" | "CDI/2336" => (false, 2336),
        "CDG" => (false, 2448),
        _ => return None,
    })
}

/// Parses a sheet (at most 1 MB of text, 99 tracks).
pub fn parse(text: &str) -> Result<Sheet, String> {
    if text.len() > 1 << 20 {
        return Err("cue sheet larger than 1 MB".into());
    }
    let mut s = Sheet::default();
    for (n, line) in text.lines().enumerate() {
        let w = words(line);
        let Some(cmd) = w.first() else { continue };
        let err = |m: &str| format!("line {}: {m}", n + 1);
        match cmd.to_ascii_uppercase().as_str() {
            "FILE" => {
                let name = w.get(1).ok_or_else(|| err("FILE without a name"))?;
                let t = match w.get(2).map(|t| t.to_ascii_uppercase()).as_deref() {
                    Some("BINARY") => FileType::Binary,
                    Some("WAVE") => FileType::Wave,
                    _ => FileType::Other,
                };
                s.files.push((name.clone(), t));
            }
            "TRACK" => {
                if s.files.is_empty() {
                    return Err(err("TRACK before FILE"));
                }
                let number: u32 = w
                    .get(1)
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| err("bad track number"))?;
                let (audio, sector) = w
                    .get(2)
                    .and_then(|m| sector_size(m))
                    .ok_or_else(|| err("unknown track mode"))?;
                let expected = s.tracks.last().map_or(number, |t| t.number + 1);
                if number != expected || !(1..=MAX_TRACKS as u32).contains(&number) {
                    return Err(err("track numbers must be consecutive, 1-99"));
                }
                s.tracks.push(CueTrack {
                    number,
                    file: s.files.len() - 1,
                    audio,
                    sector,
                    index1: u32::MAX,
                    pregap: 0,
                    postgap: 0,
                });
            }
            "INDEX" | "PREGAP" | "POSTGAP" => {
                let t = s
                    .tracks
                    .last_mut()
                    .ok_or_else(|| err("index outside a track"))?;
                let time = |i: usize| {
                    w.get(i)
                        .and_then(|v| parse_mmssff(v))
                        .ok_or_else(|| err("bad time"))
                };
                match cmd.to_ascii_uppercase().as_str() {
                    "INDEX" => {
                        if w.get(1).and_then(|v| v.parse::<u32>().ok()) == Some(1) {
                            t.index1 = time(2)?;
                        }
                    }
                    "PREGAP" => t.pregap = time(1)?,
                    _ => t.postgap = time(1)?,
                }
            }
            _ => {}
        }
    }
    if s.tracks.is_empty() {
        return Err("no tracks".into());
    }
    if let Some(t) = s.tracks.iter().find(|t| t.index1 == u32::MAX) {
        return Err(format!("track {} has no INDEX 01", t.number));
    }
    Ok(s)
}

/// The table of contents of a parsed sheet whose files are in `dir`. `probe(path, wave)` gives
/// a BINARY file's size in bytes, or a WAVE file's length in frames.
pub fn disc(s: &Sheet, dir: &Path, probe: impl Fn(&Path, bool) -> io::Result<u64>) -> Option<Disc> {
    // a FILE names a file in the sheet's own folder (or below it): never an absolute path or ".."
    let mut paths: Vec<PathBuf> = Vec::with_capacity(s.files.len());
    for (n, _) in &s.files {
        let rel = PathBuf::from(n.replace('\\', "/"));
        if rel.components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        }) {
            return None;
        }
        paths.push(dir.join(rel));
    }
    let mut lens: Vec<(u32, Media)> = vec![];
    // the byte offset of the current track's INDEX 01 in its BINARY file
    let mut byte_at = 0u64;
    for (k, t) in s.tracks.iter().enumerate() {
        let (_, ftype) = s.files[t.file];
        let path = &paths[t.file];
        let first_in_file = k == 0 || s.tracks[k - 1].file != t.file;
        let next_in_file = s.tracks.get(k + 1).filter(|n| n.file == t.file);
        if first_in_file {
            byte_at = u64::from(t.index1) * u64::from(t.sector);
        }
        // frames from this INDEX 01 to the next track's, or to the end of the file
        let frames = match next_in_file {
            Some(n) => u64::from(n.index1.checked_sub(t.index1)?),
            None => match ftype {
                FileType::Binary => {
                    probe(path, false).ok()?.checked_sub(byte_at)? / u64::from(t.sector)
                }
                FileType::Wave => probe(path, true).ok()?.checked_sub(u64::from(t.index1))?,
                FileType::Other => 1,
            },
        };
        let media = match (t.audio, ftype) {
            (true, FileType::Binary) => Media::Audio {
                file: path.clone(),
                kind: FileKind::Raw {
                    byte_offset: byte_at,
                },
                start: 0,
                held: frames,
            },
            (true, FileType::Wave) => Media::Audio {
                file: path.clone(),
                kind: FileKind::Wav,
                start: u64::from(t.index1),
                held: frames,
            },
            _ => Media::Data,
        };
        // gaps between tracks that are not in this track's data (the next file's lead-in part
        // before its INDEX 01, PREGAP, POSTGAP) count to the earlier track, as on a pressed disc
        let next_gap = s.tracks.get(k + 1).map_or(0, |n| {
            n.pregap + if n.file != t.file { n.index1 } else { 0 }
        });
        let total = frames.checked_add(u64::from(t.postgap) + u64::from(next_gap))?;
        lens.push((u32::try_from(total).ok()?, media));
        if let Some(n) = next_in_file {
            byte_at = byte_at.checked_add(u64::from(n.index1 - t.index1) * u64::from(t.sector))?;
        }
    }
    Disc::from_lengths(lens)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPLIT: &str = r#"
REM a game disc ripped one file per track
FILE "Game (Track 1).bin" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
FILE "Game (Track 2).bin" BINARY
  TRACK 02 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
FILE "Game (Track 3).bin" BINARY
  TRACK 03 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
"#;

    #[test]
    fn split_bins() {
        let s = parse(SPLIT).unwrap();
        assert_eq!(s.files.len(), 3);
        assert_eq!(s.tracks[1].index1, 150);
        let sizes = |p: &Path, _: bool| -> io::Result<u64> {
            let n = p.file_name().unwrap().to_str().unwrap();
            Ok(match n {
                "Game (Track 1).bin" => 2352 * 4500,
                "Game (Track 2).bin" => 2352 * (150 + 750),
                _ => 2352 * (150 + 1500),
            })
        };
        let d = disc(&s, Path::new("/g"), sizes).unwrap();
        // track 1 data 4500 frames + track 2's 150 frame gap, as on the pressed disc
        assert_eq!(d.tracks[0].frames, 4650);
        assert_eq!(d.tracks[1].start, 150 + 4650);
        assert_eq!(d.tracks[1].frames, 750 + 150);
        assert_eq!(d.tracks[2].frames, 1500);
        assert_eq!(
            d.tracks[1].media,
            Media::Audio {
                file: PathBuf::from("/g/Game (Track 2).bin"),
                kind: FileKind::Raw {
                    byte_offset: 2352 * 150
                },
                start: 0,
                held: 750
            }
        );
        assert_eq!(d.tracks[0].media, Media::Data);
    }

    #[test]
    fn one_bin() {
        let s = parse(
            "FILE game.bin BINARY\nTRACK 01 MODE1/2048\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nPREGAP 00:02:00\nINDEX 01 01:00:00\nTRACK 03 AUDIO\nINDEX 00 01:10:00\nINDEX 01 01:12:00\n",
        )
        .unwrap();
        let d = disc(&s, Path::new("/g"), |_, _| {
            Ok(4500 * 2048 + 900 * 2352 + 300 * 2352)
        })
        .unwrap();
        assert_eq!(d.tracks[0].frames, 4500 + 150); // + track 2's PREGAP
        assert_eq!(d.tracks[1].frames, 900);
        assert_eq!(
            d.tracks[2].media,
            Media::Audio {
                file: PathBuf::from("/g/game.bin"),
                kind: FileKind::Raw {
                    byte_offset: 4500 * 2048 + 900 * 2352
                },
                start: 0,
                held: 300
            }
        );
        assert_eq!(d.tracks[2].frames, 300);
        // the file ends where track 3 starts: a track of no frames is no disc
        assert!(disc(&s, Path::new("/g"), |_, _| Ok(4500 * 2048 + 900 * 2352)).is_none());
    }

    #[test]
    fn wave_files() {
        let s = parse("FILE \"a b.wav\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:10:00\n").unwrap();
        let d = disc(&s, Path::new("/m"), |_, wave| {
            assert!(wave);
            Ok(1500)
        })
        .unwrap();
        assert_eq!(d.tracks[0].frames, 750);
        assert_eq!(d.tracks[1].frames, 750);
        assert_eq!(
            d.tracks[1].media,
            Media::Audio {
                file: PathBuf::from("/m/a b.wav"),
                kind: FileKind::Wav,
                start: 750,
                held: 750
            }
        );
    }

    #[test]
    fn rejects() {
        assert!(parse("").is_err());
        assert!(parse("TRACK 01 AUDIO\nINDEX 01 00:00:00").is_err());
        assert!(parse("FILE a BINARY\nTRACK 01 AUDIO").is_err());
        assert!(parse("FILE a BINARY\nTRACK 01 WEIRD\nINDEX 01 00:00:00").is_err());
        // FILE names outside the sheet's folder
        for name in ["../x.bin", "/etc/x.bin", "a\\..\\..\\x.bin"] {
            let s = parse(&format!(
                "FILE \"{name}\" BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n"
            ))
            .unwrap();
            assert!(
                disc(&s, Path::new("/g"), |_, _| Ok(2352 * 100)).is_none(),
                "{name}"
            );
        }
        assert!(parse("FILE a BINARY\nTRACK 02 AUDIO\nINDEX 01 00:00:00\nTRACK 04 AUDIO\nINDEX 01 00:01:00").is_err());
        let s = parse(
            "FILE a BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:00:00\n",
        )
        .unwrap();
        // a track of no frames before the next one: no disc
        assert!(disc(&s, Path::new("/"), |_, _| Ok(2352 * 10)).is_none());
        // INDEX 01 going backwards
        let s = parse(
            "FILE a BINARY\nTRACK 01 AUDIO\nINDEX 01 00:01:00\nTRACK 02 AUDIO\nINDEX 01 00:00:00\n",
        )
        .unwrap();
        assert!(disc(&s, Path::new("/"), |_, _| Ok(2352 * 1000)).is_none());
    }

    #[test]
    fn no_panic_on_garbage() {
        let mut seed = 7u32;
        let base = SPLIT.as_bytes();
        for _ in 0..20000 {
            let mut t = base.to_vec();
            for _ in 0..3 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let i = (seed >> 8) as usize % t.len();
                let a = b"0123456789: \"\nAUDIOINDEXTRACKFILE";
                t[i] = a[(seed >> 3) as usize % a.len()];
            }
            if let Ok(s) = parse(&String::from_utf8_lossy(&t)) {
                let _ = disc(&s, Path::new("/"), |_, _| Ok(u64::from(seed)));
            }
        }
    }
}
