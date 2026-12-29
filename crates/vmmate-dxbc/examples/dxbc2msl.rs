//! `dxbc2msl <file.dxbc> [msl-opt-bits]`: print the translated Metal Shading Language
//! (review/debugging); `msl-opt-bits` is an `MslOpt` bit set (e.g. 15 = CB | SRVBUF | WIDE | SPECLOAD, 31 = ALL with HWLD).
fn main() {
    let mut args = std::env::args().skip(1);
    let usage = "usage: dxbc2msl <file.dxbc> [msl-opt-bits]";
    let path = args.next().expect(usage);
    let bits = args.next().map_or(0, |b| b.parse().expect(usage));
    let bytes = std::fs::read(&path).expect("read");
    let opts = vmmate_dxbc::msl::Options {
        msl: vmmate_dxbc::msl::MslOpt(bits),
        ..Default::default()
    };
    match vmmate_dxbc::msl::translate_with(&bytes, opts) {
        Ok(t) => print!("{}", t.source),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
