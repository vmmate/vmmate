// vmmate-media (GPL-3.0-or-later, see crates/vmmate-media)
// The decodebin fuzz entry point, shared by fuzz_targets/decodebin.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_media::splitter;

pub fn run(data: &[u8]) {
    static ON: std::sync::Once = std::sync::Once::new();
    ON.call_once(|| {
        if std::env::var_os("VMMATE_MEDIA_GAPS").is_none() {
            // SAFETY: set once, before the first gaps() read, while no other thread runs: libFuzzer
            // runs the target on one thread; tests/fuzz32.rs sets the variable before the driver
            // starts its watchdog, so this is not reached there.
            unsafe { std::env::set_var("VMMATE_MEDIA_GAPS", "1") }
        }
    });
    let mut src = data;
    let _ = splitter::avi(&mut src);
    let mut src = data;
    let Ok(p) = splitter::decodebin(&mut src) else {
        return;
    };
    for s in &p.streams {
        let mut r = splitter::Reorder::new(splitter::decodebin_frame_duration(s));
        for pk in &s.packets {
            let end = pk.offset + pk.size as u64;
            assert!(end <= data.len() as u64);
            r.push(pk.size as usize, pk.start);
            if let Some(c) = &s.decode {
                let raw = data[pk.offset as usize..end as usize].to_vec();
                let _ = splitter::decoder_input(c, raw, pk.sync);
            }
        }
        for (i, pk) in s.packets.iter().enumerate() {
            if r.next(Some(pk.start), i % 2 == 1).is_none() {
                break;
            }
            r.take();
        }
    }
}
