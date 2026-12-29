//! Print the installer intel of each file named on the command line, as JSON lines.
//!
//!   cargo run -p vmmate-compatdb --example installer-intel -- setup.exe program.exe ...

fn main() {
    for p in std::env::args().skip(1) {
        match vmmate_compatdb::installer_intel_file(std::path::Path::new(&p)) {
            Ok(i) => println!("{p}\t{}", serde_json::to_string(&i).unwrap_or_default()),
            Err(e) => println!("{p}\terror: {e}"),
        }
    }
}
