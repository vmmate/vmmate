#![no_main]
//! D3DPreprocess over arbitrary source, with an include handler that serves the input's own
//! pieces (so includes, #pragma once and nesting get exercised).

use libfuzzer_sys::fuzz_target;
use vmmate_d3dcompiler::preprocess::{Includer, preprocess};

struct Pieces<'a>(Vec<&'a [u8]>);

impl Includer for Pieces<'_> {
    fn open(&mut self, _: bool, name: &[u8], _: usize) -> Option<(Vec<u8>, usize)> {
        let k = name.first().map_or(0, |&c| usize::from(c) % (self.0.len() + 1));
        self.0.get(k).map(|p| (p.to_vec(), k + 1))
    }
    fn close(&mut self, _: usize) {}
}

fuzz_target!(|data: &[u8]| {
    let mut parts = data.split(|&b| b == 0);
    let main = parts.next().unwrap_or_default();
    let mut inc = Pieces(parts.collect());
    let out = preprocess(main, b"fuzz.hlsl", &[(b"A".to_vec(), b"1".to_vec())], &mut inc);
    assert!(out.failed || out.messages.iter().all(|&c| c != 0));
});
