// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsound/LICENSE)
// The wfx fuzz entry point, shared by fuzz_targets/wfx.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver), so both fuzz the same code.
//
// A WAVEFORMATEX(TENSIBLE) an app passes to CreateSoundBuffer or the primary's SetFormat, read
// as com.rs reads it (Wfx::read over at least 18 + cbSize bytes, the caller's contract), copied
// (DSOUND_CopyFormat), checked as a secondary and as a primary format, and for an accepted
// primary format the device format device.rs derives from it (wfx_ext), read back.
// Input: two flag bytes (DSBCAPS low/high bits, from8), then the format.
use vmmate_dsound::logic::*;

pub fn run(data: &[u8]) {
    if data.len() < 2 {
        return;
    }
    let flags = u32::from(data[0]) | u32::from(data[1] & 0x7f) << 8 | u32::from(data[1] >> 7) << 17;
    let from8 = data[0] & 1 != 0;
    let mut f = data[2..].to_vec();
    f.resize(f.len().max(18), 0);
    let tag = u16::from_le_bytes([f[0], f[1]]);
    if tag != WAVE_FORMAT_PCM {
        let cb = usize::from(u16::from_le_bytes([f[16], f[17]]));
        f.resize(f.len().max(18 + cb), 0);
    }
    // SAFETY: f holds a WAVEFORMATEX and cbSize more bytes.
    let w = unsafe { Wfx::read(f.as_ptr()) };
    let _ = (w.is_float(), w.kind());
    // SAFETY: as above.
    let copy = unsafe { copy_format(f.as_ptr()) };
    assert_eq!(
        copy.len(),
        if w.tag == WAVE_FORMAT_PCM {
            18
        } else {
            18 + usize::from(w.cb)
        }
    );
    // SAFETY: the copy is a whole WAVEFORMATEX with its cbSize bytes.
    let back = unsafe { Wfx::read(copy.as_ptr()) };
    assert_eq!(
        (back.tag, back.channels, back.rate, back.bits),
        (w.tag, w.channels, w.rate, w.bits)
    );
    if check_secondary(&w, flags, from8) == DS_OK {
        assert!(w.channels > 0 && w.block > 0);
        let _ = w.kind();
    }
    if check_primary_format(&w) == DS_OK
        && (back.tag == WAVE_FORMAT_PCM || back.tag == WAVE_FORMAT_IEEE_FLOAT)
    {
        // device.rs's mix format for a PCM or float primary format (the app's, as copied)
        let float = back.tag == WAVE_FORMAT_IEEE_FLOAT;
        let bits = if float { 32 } else { back.bits };
        let sub = if float { SUBTYPE_FLOAT } else { SUBTYPE_PCM };
        let mut v = wfx_ext(back.channels, back.rate, back.bits, bits, 0, sub);
        v[14..16].copy_from_slice(&bits.to_le_bytes());
        assert_eq!(v.len(), 40);
        // SAFETY: a WAVEFORMATEXTENSIBLE of 40 bytes.
        let e = unsafe { Wfx::read(v.as_ptr()) };
        let _ = (e.kind(), check_primary_format(&e));
        let _ = lowlat_timing(e.rate, lowlat_period_frames(e.rate), e.rate / 10);
        let _ = classic_timing(e.rate, 100_000, e.rate / 10);
    }
}
