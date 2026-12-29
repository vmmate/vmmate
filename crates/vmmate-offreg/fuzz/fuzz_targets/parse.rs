//! Hostile hive files: the reader must never panic (panic=abort in the DLL), and whatever it
//! accepts must serialise and parse back to the same registry.
#![no_main]
use libfuzzer_sys::fuzz_target;
use vmmate_offreg::{read, write};

fn dump(h: &vmmate_offreg::hive::Hive) -> Vec<(Vec<u16>, usize, usize)> {
    let mut out = Vec::new();
    let mut stack = vec![vmmate_offreg::hive::ROOT];
    while let Some(k) = stack.pop() {
        let key = h.key(k);
        out.push((key.uname.clone(), key.values.len(), key.children.len()));
        stack.extend(&key.children);
    }
    out.sort();
    out
}

fuzz_target!(|data: &[u8]| {
    // the base block checksum is cheap for the fuzzer to break: fix it up half the time so the
    // deep paths are reached
    let mut owned;
    let mut input = data;
    if data.len() > 512 && data[0] & 1 == 1 {
        owned = data.to_vec();
        let s = vmmate_offreg::regf::base_checksum(&owned[..512]);
        owned[508..512].copy_from_slice(&s.to_le_bytes());
        input = &owned;
    }
    if let Ok(h) = read::parse(input) {
        for minor in [3, 5] {
            let b = write::serialize(&h, minor).expect("an accepted hive serialises");
            let back = read::parse(&b).expect("our own output parses");
            assert_eq!(dump(&back), dump(&h));
        }
    }
});
