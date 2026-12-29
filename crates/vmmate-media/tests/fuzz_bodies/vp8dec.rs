// vmmate-media (GPL-3.0-or-later, see crates/vmmate-media)
// The vp8dec fuzz entry point, shared by fuzz_targets/vp8dec.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_media::vp8dec::Vp8Decoder;

pub fn run(data: &[u8]) {
    let mut d = Vp8Decoder::new();
    let mut at = 0;
    while at + 2 <= data.len() {
        let n = u16::from_le_bytes([data[at], data[at + 1]]) as usize;
        at += 2;
        let f = &data[at..data.len().min(at + n)];
        at += f.len();
        d.push(f, None);
        while let Some(p) = d.pop() {
            assert!(p.width as usize <= p.stride && p.y.len() >= p.stride * p.height as usize);
        }
    }
}
