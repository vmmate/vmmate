//! Print a DXIL container's module and metadata:
//! `cargo run -p vmmate-dxil --example dxil-dump -- file.cso`
fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: dxil-dump <file>");
        std::process::exit(2);
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{path}: {e}");
            std::process::exit(1);
        }
    };
    match vmmate_dxil::parse(&bytes) {
        Ok(s) => {
            print!("{}", vmmate_dxil::print::module(&s.module));
            println!("{:#?}", s.info);
        }
        Err(e) => {
            eprintln!("{path}: {e}");
            std::process::exit(1);
        }
    }
}
