#![no_main]
//! Any text through the report parser: no panic, every cap held, and the key and id of what it
//! finds are computed (debug assertions on with -a: an overflow is a crash).
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    if let Some(s) = vmmate_crashsig::parse(&text) {
        assert!(s.frames.len() <= vmmate_crashsig::MAX_FRAMES);
        assert!(s.exception.len() <= vmmate_crashsig::MAX_SYMBOL);
        assert!(s.detail.as_ref().is_none_or(|x| x.len() <= vmmate_crashsig::MAX_SYMBOL));
        for f in &s.frames {
            assert!(f.module.len() <= vmmate_crashsig::MAX_MODULE);
            assert!(f.symbol.as_ref().is_none_or(|x| x.len() <= vmmate_crashsig::MAX_SYMBOL));
        }
        let k = s.key();
        assert!(k.len() < 2048, "key of {} bytes", k.len());
        assert!(s.id().starts_with(vmmate_crashsig::ID_PREFIX));
    }
});
