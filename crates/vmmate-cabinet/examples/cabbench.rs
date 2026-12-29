// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
//! Day-1 benchmark: single-threaded LZX decode of every folder of a cabinet, with
//! checksums, as Wine's FDICopy does it. `cabbench <file.cab> [dump-file]`: the dump is every file's
//! bytes in CFFILE order, for a byte comparison with Wine's cabinet.dll.

use std::io::Write;
use std::time::Instant;
use vmmate_cabinet::cab::{Cabinet, decode_folder};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let d = std::fs::read(&args[1]).expect("read cabinet");
    let cab = Cabinet::parse(&d).expect("parse");
    let dump = args.get(2);
    let t = Instant::now();
    let mut total = 0u64;
    let mut out = dump.map(|p| std::io::BufWriter::new(std::fs::File::create(p).expect("dump")));
    let mut streams = Vec::new();
    let mut cache = None;
    for (fi, f) in cab.folders.iter().enumerate() {
        let mut stream = Vec::new();
        let n = decode_folder(&d, &cab, f, &mut cache, |frame| {
            if out.is_some() {
                stream.extend_from_slice(frame);
            }
        })
        .unwrap_or_else(|e| {
            if let Ok(p) = std::env::var("CABBENCH_PARTIAL") {
                std::fs::write(p, &stream).expect("partial");
            }
            panic!("folder {fi}: {e:?}")
        });
        total += n;
        streams.push(stream);
    }
    let s = t.elapsed().as_secs_f64();
    if let Some(w) = out.as_mut() {
        for file in &cab.files {
            let o = file.folder_offset as usize;
            w.write_all(&streams[file.folder as usize][o..o + file.size as usize])
                .expect("write");
        }
    }
    println!(
        "rust {}: folders {} out {} bytes {:.3} s {:.1} MB/s",
        args[1],
        cab.folders.len(),
        total,
        s,
        total as f64 / s / 1e6
    );
}
