// vmmate-media (GPL-3.0-or-later, see crates/vmmate-media)
// The mpeg2dec fuzz entry point, shared by fuzz_targets/mpeg2dec.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_media::mpeg2dec::Mpeg2Decoder;
use vmmate_media::mpegvideo::AuSplitter;

pub fn run(data: &[u8]) {
    let mut d = Mpeg2Decoder::new();
    let mut split = AuSplitter::new();
    let mut aus = split.push(data, None);
    aus.extend(split.push(&[0, 0, 1, 0xb7], None));
    for au in aus {
        d.push(&au.data, None);
        while let Some(f) = d.pop() {
            assert!(f.width as usize <= f.stride && f.y.len() >= f.stride * f.height as usize);
        }
    }
    d.drain();
    while let Some(f) = d.pop() {
        assert!(f.width as usize <= f.stride && f.y.len() >= f.stride * f.height as usize);
    }
}
