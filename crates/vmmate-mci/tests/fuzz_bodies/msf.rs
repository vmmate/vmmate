// SPDX-License-Identifier: GPL-3.0-or-later
// The msf fuzz entry point, shared by fuzz_targets/msf.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver), so both fuzz the same code.
//
// The MCI time formats on their own (MSF, TMSF, milliseconds, sample counts: round trips where
// the format can hold the value) and the MCI command script on a disc of fuzzed track lengths.
// Input: a track count byte, then per track a u32 LE length whose top bit marks a data track, then
// the script.
use std::path::PathBuf;
use vmmate_mcicda::disc::{FileKind, Media};

include!("mci_script.rs");

pub fn run(data: &[u8]) {
    let Some((&count, rest)) = data.split_first() else {
        return;
    };
    let n = usize::from(count % 100).min(rest.len() / 4);
    let (lens, script) = rest.split_at(n * 4);
    for &c in lens
        .as_chunks::<4>()
        .0
        .iter()
        .chain(script.as_chunks::<4>().0)
        .take(64)
    {
        let v = u32::from_le_bytes(c);
        if let Some(f) = msf::from_msf(v) {
            assert_eq!(msf::from_msf(msf::to_msf(f)), Some(f), "msf {v:#x}");
        }
        if let Some((t, off)) = msf::from_tmsf(v) {
            assert_eq!(
                msf::from_tmsf(msf::to_tmsf(t, off)),
                Some((t, off)),
                "tmsf {v:#x}"
            );
        }
        let f = v % (255 * 60 * msf::FPS);
        assert_eq!(msf::from_msf(msf::to_msf(f)), Some(f));
        assert!(msf::ms_to_frames(msf::pos_to_ms(f)) >= f);
        let _ = (msf::len_to_ms(v), msf::ms_to_frames(v), msf::pos_to_ms(v));
        let rate = 8000 + v % 184_001;
        let s = msf::frames_to_samples(u64::from(v), rate);
        assert!(msf::samples_to_frames(s, rate) <= u64::from(v));
        let _ = msf::samples_to_frames(u64::from(v) << 24, v);
        let _ = msf::TimeFormat::from_mci(v).map(msf::TimeFormat::mci);
        let _ = msf::parse_mmssff(&format!("{}:{}:{}", v >> 20, v >> 10 & 0x3ff, v & 0x3ff));
    }
    let tracks = lens
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            let v = u32::from_le_bytes(c);
            let media = if v >> 31 != 0 {
                Media::Data
            } else {
                Media::Audio {
                    file: PathBuf::from(format!("Track{:02}.wav", i + 1)),
                    kind: [
                        FileKind::Wav,
                        FileKind::Ogg,
                        FileKind::Raw {
                            byte_offset: u64::from(v),
                        },
                    ][i % 3]
                        .clone(),
                    start: u64::from(v & 0xffff),
                    held: u64::from(v >> 8),
                }
            };
            (v & 0x7fff_ffff, media)
        })
        .collect();
    let Some(disc) = Disc::from_lengths(tracks) else {
        return;
    };
    mci_script(disc, script);
}
