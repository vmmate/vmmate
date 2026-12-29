//! Where a game's disc is: a CUE sheet or TrackNN files in the game's folder (or its parent,
//! or the current directory), or what VMMATE_CDAUDIO names (a folder or a .cue file; "0" turns
//! the virtual disc off).

use crate::cue;
use crate::disc::{Disc, FileKind, MAX_TRACKS, Media};
use crate::msf::FPS;
use crate::source;
use std::path::{Path, PathBuf};

/// The data track a TrackNN layout implies when it has no Track01 audio file (the game's
/// files on the original disc; its real size is unknown).
pub const DATA_FRAMES: u32 = 20 * 60 * FPS;
/// A track number missing between two present ones: a short data track keeps the numbering.
pub const GAP_FRAMES: u32 = 2 * FPS;
/// At most this many directory entries are looked at for .cue files per folder.
const MAX_ENTRIES: usize = 4096;

/// Folders under a root that may hold TrackNN files (compared ignoring case), then the root.
const MUSIC_DIRS: [&str; 1] = ["music"];

/// What a disc was made from (for the log and `info cdaudio file`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub disc: Disc,
    pub from: PathBuf,
}

fn has_audio(d: &Disc) -> bool {
    d.tracks.iter().any(|t| t.audio())
}

/// A folder's entries (at most MAX_ENTRIES) as (lower-cased name, path), listed once: names
/// match ignoring case on any file system, without a lookup per candidate name.
fn entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut v: Vec<(String, PathBuf)> = rd
        .take(MAX_ENTRIES)
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().to_lowercase(), e.path()))
        .collect();
    v.sort();
    v
}

/// A disc from a CUE sheet.
pub fn from_cue(path: &Path) -> Option<Found> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 1 << 20 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let sheet = cue::parse(&String::from_utf8_lossy(&bytes)).ok()?;
    let dir = path.parent()?;
    let disc = cue::disc(&sheet, dir, |p, wave| {
        if wave {
            source::frames(p, &FileKind::Wav)
        } else {
            std::fs::metadata(p).map(|m| m.len())
        }
    })?;
    has_audio(&disc).then(|| Found {
        disc,
        from: path.to_path_buf(),
    })
}

/// A disc from TrackNN.ogg / TrackNN.wav files among a folder's entries (Track01 missing: a
/// data track; a gap in the numbering: a short data track).
fn from_tracks(dir: &Path, list: &[(String, PathBuf)]) -> Option<Found> {
    let mut found: Vec<Option<(PathBuf, FileKind, u32)>> = vec![None; MAX_TRACKS + 1];
    let mut last = 0;
    for (name, path) in list {
        let Some(rest) = name.strip_prefix("track") else {
            continue;
        };
        let Some((num, ext)) = rest.split_once('.') else {
            continue;
        };
        let kind = match ext {
            "ogg" => FileKind::Ogg,
            "wav" => FileKind::Wav,
            _ => continue,
        };
        let Ok(n) = num.parse::<usize>() else {
            continue;
        };
        if num.len() != 2 || !(1..=MAX_TRACKS).contains(&n) || found[n].is_some() {
            continue;
        }
        let frames = source::frames(path, &kind)
            .ok()
            .and_then(|f| u32::try_from(f).ok());
        if let Some(frames) = frames.filter(|&f| f > 0) {
            found[n] = Some((path.clone(), kind, frames));
            last = last.max(n);
        }
    }
    if last == 0 {
        return None;
    }
    let lens = (1..=last)
        .map(|n| match found[n].take() {
            Some((file, kind, frames)) => (
                frames,
                Media::Audio {
                    file,
                    kind,
                    start: 0,
                    held: u64::from(frames),
                },
            ),
            None => (if n == 1 { DATA_FRAMES } else { GAP_FRAMES }, Media::Data),
        })
        .collect();
    let disc = Disc::from_lengths(lens)?;
    Some(Found {
        disc,
        from: dir.to_path_buf(),
    })
}

/// The disc in one root: its CUE sheets first (by name), then TrackNN files in its music
/// folder, then in the root itself.
pub fn in_root(root: &Path) -> Option<Found> {
    if root.is_file() {
        return root
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("cue"))
            .then(|| from_cue(root))
            .flatten();
    }
    let list = entries(root);
    list.iter()
        .filter(|(n, _)| n.ends_with(".cue"))
        .find_map(|(_, p)| from_cue(p))
        .or_else(|| {
            list.iter()
                .filter(|(n, p)| MUSIC_DIRS.contains(&n.as_str()) && p.is_dir())
                .find_map(|(_, p)| from_tracks(p, &entries(p)))
        })
        .or_else(|| from_tracks(root, &list))
}

/// The roots to look in: `config` (VMMATE_CDAUDIO) alone when set, else the executable's
/// folder, its parent and the current directory (each once). None: the virtual disc is off.
pub fn roots(config: Option<&str>, exe: Option<&Path>, cwd: Option<&Path>) -> Option<Vec<PathBuf>> {
    match config.map(str::trim) {
        Some("0") => return None,
        Some(c) if !c.is_empty() => return Some(vec![PathBuf::from(c)]),
        _ => {}
    }
    let mut v: Vec<PathBuf> = vec![];
    let dir = exe.and_then(Path::parent);
    for p in [dir, dir.and_then(Path::parent), cwd].into_iter().flatten() {
        if !p.as_os_str().is_empty() && !v.iter().any(|q| q == p) {
            v.push(p.to_path_buf());
        }
    }
    Some(v)
}

/// The first disc found in `roots`.
pub fn find(roots: &[PathBuf]) -> Option<Found> {
    roots.iter().find_map(|r| in_root(r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wav::{self, Fmt};

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmmate-mci-disc-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn wav_secs(p: &Path, secs: u32) {
        let fmt = Fmt {
            rate: 8000,
            channels: 1,
            bits: 8,
        };
        std::fs::write(p, wav::make(fmt, &vec![128u8; (8000 * secs) as usize])).unwrap();
    }

    #[test]
    fn track_files_with_a_data_track() {
        let g = dir("tracks");
        std::fs::create_dir_all(g.join("Music")).unwrap();
        wav_secs(&g.join("Music/Track02.wav"), 3);
        wav_secs(&g.join("Music/Track04.wav"), 1);
        std::fs::write(g.join("Music/Track03.wav"), b"broken").unwrap();
        let f = find(&roots(None, Some(&g.join("game.exe")), None).unwrap()).unwrap();
        assert_eq!(f.from, g.join("Music"));
        let d = &f.disc;
        assert_eq!(d.count(), 4);
        assert_eq!(d.tracks[0].media, Media::Data);
        assert_eq!(d.tracks[0].frames, DATA_FRAMES);
        assert_eq!(d.tracks[1].frames, 225);
        assert_eq!(d.tracks[2].frames, GAP_FRAMES);
        assert!(!d.tracks[2].audio());
        assert_eq!(d.tracks[3].frames, 75);
    }

    #[test]
    fn cue_first() {
        let g = dir("cue");
        wav_secs(&g.join("Track02.wav"), 2);
        std::fs::write(g.join("d.bin"), vec![0u8; 2352 * 300]).unwrap();
        std::fs::write(g.join("d.cue"), "FILE d.bin BINARY\nTRACK 01 MODE1/2352\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:02:00\n").unwrap();
        let f = in_root(&g).unwrap();
        assert_eq!(f.from, g.join("d.cue"));
        assert_eq!(f.disc.tracks[1].frames, 150);
        // the sheet itself named in VMMATE_CDAUDIO
        let r = roots(Some(g.join("d.cue").to_str().unwrap()), None, None).unwrap();
        assert_eq!(find(&r).unwrap().from, g.join("d.cue"));
        // a sheet without audio is not a disc: the track files are used
        std::fs::write(
            g.join("d.cue"),
            "FILE d.bin BINARY\nTRACK 01 MODE1/2352\nINDEX 01 00:00:00\n",
        )
        .unwrap();
        assert_eq!(in_root(&g).unwrap().from, g);
    }

    #[test]
    fn names_ignore_case() {
        let g = dir("case");
        std::fs::create_dir_all(g.join("MUSIC")).unwrap();
        wav_secs(&g.join("MUSIC/TRACK01.WAV"), 1);
        wav_secs(&g.join("MUSIC/track2.wav"), 1); // not two digits: ignored
        std::fs::write(g.join("MUSIC/Track03.ogg"), b"not vorbis").unwrap();
        wav_secs(&g.join("MUSIC/Track03.wav"), 2); // the broken .ogg falls back to the .wav
        let f = in_root(&g).unwrap();
        assert_eq!(f.disc.count(), 3);
        assert!(f.disc.tracks[0].audio());
        assert!(!f.disc.tracks[1].audio());
        assert_eq!(f.disc.tracks[2].frames, 150);
    }

    #[test]
    fn roots_and_off() {
        assert_eq!(roots(Some("0"), Some(Path::new("/g/a.exe")), None), None);
        assert_eq!(
            roots(None, Some(Path::new("/g/bin/a.exe")), Some(Path::new("/g"))).unwrap(),
            vec![PathBuf::from("/g/bin"), PathBuf::from("/g")]
        );
        assert!(find(&[dir("empty")]).is_none());
    }
}
