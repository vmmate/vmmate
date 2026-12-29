#![no_main]
//! D3DDecompressShaders on arbitrary input; compress/decompress round trip of the input split
//! into shaders.

use libfuzzer_sys::fuzz_target;
use vmmate_d3dcompiler::compress;

fuzz_target!(|data: &[u8]| {
    let _ = compress::decompress(data);
    let _ = compress::lz_decompress(data, data.len().saturating_mul(4).min(1 << 20));
    let shaders: Vec<&[u8]> = data.split(|&b| b == 0xff).collect();
    let packed = compress::compress(&shaders, compress::KEEP_ALL_PARTS).expect("within the limits");
    let back = compress::decompress(&packed).expect("our own output decompresses");
    assert_eq!(back.len(), shaders.len());
    for (a, b) in back.iter().zip(&shaders) {
        assert_eq!(a.as_slice(), *b);
    }
});
