//! vmmate-ntlm-auth: started by Wine's msv1_0 (engine patch "msv1_0: start vmmate-ntlm-auth") with Samba
//! ntlm_auth's arguments; speaks the helper protocol on stdin/stdout until stdin closes.
//!   --helper-protocol=ntlmssp-client-1 [--username=U] [--domain=D] [--use-cached-creds]
//!   --helper-protocol=squid-2.5-ntlmssp
//!   --version

use std::io::Write;
use vmmate_ntlm::helper::{Helper, Line, Mode, read_line};

fn main() {
    let (mut mode, mut user, mut domain, mut cached) = (None, None, None, false);
    for a in std::env::args().skip(1) {
        if let Some(p) = a.strip_prefix("--helper-protocol=") {
            mode = match p {
                "ntlmssp-client-1" => Some(Mode::Client),
                "squid-2.5-ntlmssp" => Some(Mode::Server),
                _ => None,
            };
        } else if let Some(u) = a.strip_prefix("--username=") {
            user = Some(u.to_string());
        } else if let Some(d) = a.strip_prefix("--domain=") {
            domain = Some(d.to_string());
        } else if a == "--use-cached-creds" {
            cached = true;
        } else if a == "--version" {
            println!("Version 4.0.0-vmmate");
            return;
        }
    }
    let Some(mode) = mode else {
        eprintln!("vmmate-ntlm-auth: --helper-protocol=ntlmssp-client-1 or squid-2.5-ntlmssp");
        std::process::exit(1);
    };
    let mut helper = Helper::new(mode, vmmate_ntlm::host::host(), user, domain, cached);
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    let mut input = stdin.lock();
    loop {
        let reply = match read_line(&mut input) {
            Line::End => return,
            Line::TooLong => "BH Line too long".to_string(),
            Line::Text(line) => helper.handle(line.trim_end_matches(['\n', '\r'])),
        };
        if writeln!(out, "{reply}").and_then(|_| out.flush()).is_err() {
            return;
        }
    }
}
