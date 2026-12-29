//! The record decoder's fuzz entry point under the wine-hosted mutation driver
//! (tests/fuzz32/driver.rs at the repository root), for the i686 build under wine32, where libFuzzer
//! has no runtime (and as a debug-asserted x86_64 test). Every decoded record must re-encode to a
//! record that decodes to the same command. Ignored: they run only when asked, with a corpus, e.g.
//!   cargo test -p vmmate-gpucmd --test fuzz32 -- --ignored --exact seeds   (VMMATE_FUZZ32_CORPUS=dir)
//!   VMMATE_FUZZ32_CORPUS=Z:/dir cargo test -p vmmate-gpucmd --test fuzz32 \
//!     --target i686-pc-windows-gnu -- --ignored --exact --nocapture decode

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

use vmmate_gpucmd::{Ext, decode_any_record, encode_record};

fn decode(data: &[u8]) {
    if let Ok(c) = decode_any_record(data) {
        let bytes = encode_record(&c);
        let again = decode_any_record(&bytes).expect("a re-encoded record decodes");
        assert_eq!(encode_record(&again), bytes, "re-encoding is stable");
    }
}

#[test]
#[ignore]
fn decode_records() {
    driver::run("decode", 1 << 12, decode);
}

/// Writes seed records (the D3D12 stream-output commands, docs/designs/d3d12-streamout.md) to
/// `$VMMATE_FUZZ32_CORPUS/decode/`.
#[test]
#[ignore]
fn seeds() {
    let Ok(dir) = std::env::var("VMMATE_FUZZ32_CORPUS") else {
        return;
    };
    let dir = std::path::Path::new(&dir).join("decode");
    std::fs::create_dir_all(&dir).unwrap();
    let cmds = [
        Ext::SetStreamOutputTargets12 {
            buffers: [7, 0, 9, 0],
            offsets: [0, 0, 256, 0],
            sizes: [4096, 0, 64, 0],
            filled: [8, 0, 0, 0],
            filled_offsets: [8188, 0, 0, 0],
        },
        Ext::StreamOutputQuery {
            buffer: 5,
            offset: 24,
        },
        Ext::ResolveStreamOutputQueries {
            src: 3,
            src_offset: 16,
            count: 4,
            dst: 4,
            dst_offset: 8,
            zero: false,
        },
    ];
    for (i, c) in cmds.iter().enumerate() {
        std::fs::write(dir.join(format!("so12-{i}")), encode_record(c)).unwrap();
    }
}

/// The Cmd12 reader (D3D12-native lists): the same body as the cargo-fuzz target
/// fuzz/fuzz_targets/cmd12.rs, here for i686 under wine32 (usize is 32 bits there).
#[test]
#[ignore]
fn decode_cmd12() {
    driver::run("cmd12", 1 << 16, vmmate_gpucmd::cmd12::fuzz_stream);
}

/// Writes a Cmd12 seed (id limit, then a short list) to $VMMATE_FUZZ32_CORPUS/cmd12/.
#[test]
#[ignore]
fn seeds_cmd12() {
    use vmmate_gpucmd::cmd12::{Bind, Cmd12, Writer};
    use vmmate_gpucmd::wire::List;
    let Ok(dir) = std::env::var("VMMATE_FUZZ32_CORPUS") else {
        return;
    };
    let dir = std::path::Path::new(&dir).join("cmd12");
    std::fs::create_dir_all(&dir).unwrap();
    let mut v = 64u32.to_le_bytes().to_vec();
    let mut w = Writer::new(&mut v);
    for c in [
        Cmd12::SetRootSig {
            bind: Bind::Graphics,
            sig: 3,
        },
        Cmd12::RootConsts {
            bind: Bind::Graphics,
            param: 0,
            first: 0,
            values: List::Slice(&[1, 2]),
        },
        Cmd12::SetPso { pso: 4 },
        Cmd12::Targets {
            rtvs: List::Slice(&[5]),
            dsv: 6,
            flags: 0,
        },
        Cmd12::Draw {
            vertices: 3,
            instances: 1,
            first_vertex: 0,
            first_instance: 0,
        },
    ] {
        w.push(&c).unwrap();
    }
    std::fs::write(dir.join("list-0"), v).unwrap();
}
