// SPDX-License-Identifier: GPL-3.0-or-later
// The cue fuzz entry point, shared by fuzz_targets/cue.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver), so both fuzz the same code.
//
// A CUE sheet beside the game (app-controlled text) -> Sheet -> disc() with a fake probe -> the
// MCI command script on the disc. Input: an 8-byte probe base (u64 LE: a BINARY file's size, a
// WAVE file's frames; each file adds its index times the next 4 bytes), a u16 LE sheet length,
// the sheet, then the script.
use std::path::Path;
use vmmate_mcicda::cue;

include!("mci_script.rs");

pub fn run(data: &[u8]) {
    if data.len() < 14 {
        return;
    }
    let base = u64::from_le_bytes(data[0..8].try_into().unwrap());
    let step = u64::from(u32::from_le_bytes(data[8..12].try_into().unwrap()));
    let n = usize::from(u16::from_le_bytes([data[12], data[13]])).min(data.len() - 14);
    let (text, script) = data[14..].split_at(n);
    let Ok(sheet) = cue::parse(&String::from_utf8_lossy(text)) else {
        return;
    };
    for t in &sheet.tracks {
        assert!(t.file < sheet.files.len() && (1..=99).contains(&t.number));
    }
    let files: Vec<String> = sheet
        .files
        .iter()
        .map(|(n, _)| n.replace('\\', "/"))
        .collect();
    let probe = |p: &Path, _wave: bool| {
        let i = files.iter().position(|f| p.ends_with(f)).unwrap_or(0) as u64;
        Ok(base.wrapping_add(step.wrapping_mul(i)))
    };
    let Some(disc) = cue::disc(&sheet, Path::new("/game/cd"), probe) else {
        return;
    };
    mci_script(disc, script);
}
