//! The fuzz bodies (the code cargo-fuzz runs from ../../fuzz/fuzz_targets) on fixed seeds, so the
//! host tests keep them compiling and catch a regression of their invariants without libFuzzer.

mod ntlm_msg {
    include!("ntlm_msg.rs");
}
mod ntlm_helper {
    include!("ntlm_helper.rs");
}

use vmmate_ntlm::helper::b64_encode;
use vmmate_ntlm::msg::*;

/// A deterministic byte stream for the seeds' mutations.
fn xorshift(seed: &mut u64) -> u8 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed as u8
}

fn messages() -> Vec<Vec<u8>> {
    let info = av_pairs(&[
        (AV_NB_COMPUTER, &utf16le("VMMATE")),
        (AV_TIMESTAMP, &7u64.to_le_bytes()),
    ]);
    vec![
        negotiate(0xe208_8297),
        challenge(&Challenge {
            flags: NEGOTIATE_UNICODE | NEGOTIATE_TARGET_INFO | NEGOTIATE_128 | NEGOTIATE_KEY_EXCH,
            server_challenge: [1, 2, 3, 4, 5, 6, 7, 8],
            target_name: "VMMATE".into(),
            target_info: info,
        }),
        challenge(&Challenge {
            flags: NEGOTIATE_OEM,
            server_challenge: [9; 8],
            target_name: "\u{fffd}x".into(),
            target_info: vec![],
        }),
        authenticate(&Authenticate {
            flags: NEGOTIATE_UNICODE | NEGOTIATE_KEY_EXCH,
            lm_response: vec![0; 24],
            nt_response: vec![2; 60],
            domain: "D".into(),
            user: "vmmate".into(),
            workstation: "WS".into(),
            encrypted_session_key: vec![3; 16],
        }),
    ]
}

#[test]
fn ntlm_msg_seeds() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for m in messages() {
        for sel in [0u8, 1, 0x2f, 0xff] {
            let mut d = vec![sel];
            d.extend_from_slice(&m);
            ntlm_msg::run(&d);
            for n in 0..d.len() {
                ntlm_msg::run(&d[..n]);
            }
            for _ in 0..300 {
                let mut x = d.clone();
                let i = 1 + usize::from(xorshift(&mut seed)) % (x.len() - 1);
                x[i] = xorshift(&mut seed);
                ntlm_msg::run(&x);
            }
        }
    }
    ntlm_msg::run(&vec![1u8; MAX_MESSAGE + 2]);
}

/// The protocol sequences msv1_0 sends, in both modes, with the harness's macros.
fn sessions() -> Vec<Vec<u8>> {
    let neg = b64_encode(&negotiate(0xe208_8297));
    let mut out = vec![];
    for cfg in [0u8, 0x22, 0x26, 0x2e, 0xa6, 0x66, 0x31, 0x33, 0x2b, 0x13] {
        let mut s = vec![cfg];
        let lines: Vec<String> = if cfg & 1 == 0 {
            vec![
                "SF NTLMSSP_FEATURE_SIGN".into(),
                "OK".into(),
                "YR".into(),
                "\u{1}\u{f}\u{ff}".into(),
                "\u{1}\u{d}\u{ff}\u{3}\u{40}".into(),
                "\u{1}\u{e}\u{df}".into(),
                "PW dGVzdHBhc3M=".into(),
                "\u{1}\u{f}\u{ff}".into(),
                "TT AAAA".into(),
                "GF".into(),
                "GK".into(),
            ]
        } else {
            vec![
                "SF NTLMSSP_FEATURE_SEAL".into(),
                "GK".into(),
                "KK AAAA".into(),
                format!("YR {neg}"),
                "\u{1}\u{5}".into(),
                "GF".into(),
                "GK".into(),
                "YR".into(),
                "\u{1}\u{7}\u{9}\u{1}".into(),
                "YR !!".into(),
                "XX".into(),
            ]
        };
        for l in lines {
            s.extend_from_slice(l.as_bytes());
            s.extend_from_slice(b"\r\n");
        }
        out.push(s);
    }
    out
}

#[test]
fn ntlm_helper_seeds() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    for s in sessions() {
        ntlm_helper::run(&s);
        for n in (0..s.len()).step_by(3) {
            ntlm_helper::run(&s[..n]);
        }
        for _ in 0..200 {
            let mut x = s.clone();
            let i = 1 + usize::from(xorshift(&mut seed)) % (x.len() - 1);
            x[i] = xorshift(&mut seed);
            ntlm_helper::run(&x);
        }
    }
    let mut long = vec![0x26u8];
    long.extend(std::iter::repeat_n(b'A', vmmate_ntlm::helper::MAX_LINE * 2));
    long.extend_from_slice(b"\nYR\n");
    ntlm_helper::run(&long);
}

/// The genuine local logon through the server macro is accepted (the fuzz invariant's premise).
#[test]
fn ntlm_helper_macro_logon_is_accepted() {
    let mut s = vec![0x33u8];
    s.extend_from_slice(b"YR\n\x01\x01\n");
    ntlm_helper::run(&s);
}

/// The seed corpus for cargo-fuzz: VMMATE_FUZZ_SEEDS=<dir> writes <dir>/<target>/<n>.
#[test]
fn write_seeds() {
    let Some(dir) = std::env::var_os("VMMATE_FUZZ_SEEDS") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    let mut sets: Vec<(&str, Vec<Vec<u8>>)> = vec![];
    let mut msg = vec![];
    for m in messages() {
        for sel in [0u8, 1] {
            msg.push([vec![sel], m.clone()].concat());
        }
    }
    sets.push(("ntlm_msg", msg));
    sets.push(("ntlm_helper", sessions()));
    for (t, seeds) in sets {
        let d = dir.join(t);
        std::fs::create_dir_all(&d).unwrap();
        for (i, s) in seeds.iter().enumerate() {
            std::fs::write(d.join(format!("seed-{i}")), s).unwrap();
        }
    }
}
