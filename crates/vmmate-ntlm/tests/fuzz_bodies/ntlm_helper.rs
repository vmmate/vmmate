// The ntlm_helper fuzz entry point, shared by fuzz_targets/ntlm_helper.rs (libFuzzer) and
// tests/fuzz_bodies/main.rs (the host driver over fixed seeds). The bytes are what msv1_0 writes
// to the helper's stdin, read with the binary's own read_line; the base64 messages in them come
// from the network peer. A line starting with \x01 is a macro the harness expands into a real
// message (a server's CHALLENGE for a client, a genuine client's AUTHENTICATE for a server), so
// the fuzzer reaches the logon paths that need a valid HMAC.
use std::cell::Cell;
use vmmate_ntlm::helper::*;
use vmmate_ntlm::msg::*;

const KEY: [u8; 16] = [0x5a; 16];

thread_local! {
    static SEED: Cell<u64> = const { Cell::new(1) };
}

fn random(b: &mut [u8]) {
    SEED.with(|s| {
        for x in b.iter_mut() {
            let mut v = s.get();
            v ^= v << 13;
            v ^= v >> 7;
            v ^= v << 17;
            s.set(v);
            *x = v as u8;
        }
    });
}

fn host(key: bool, computer: &str) -> Host {
    Host {
        local_key: key.then_some(KEY),
        computer: computer.into(),
        now: || 0x01db_0000_0000_0000,
        random,
    }
}

/// The reply's argument after "<code> ", when there is one.
fn arg<'a>(reply: &'a str, code: &str) -> Option<&'a str> {
    reply.strip_prefix(code)?.strip_prefix(' ')
}

/// Whether a challenge names the computer the way the client decides it (MsvAvNbComputerName,
/// else the target name).
fn names(ch: &Challenge, computer: &str) -> bool {
    let name = av_get(&ch.target_info, AV_NB_COMPUTER).map_or_else(
        || ch.target_name.clone(),
        |v| {
            let u: Vec<u16> = v
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16_lossy(&u)
        },
    );
    name.eq_ignore_ascii_case(computer)
}

const FLAG_POOL: [u32; 8] = [
    NEGOTIATE_UNICODE,
    NEGOTIATE_SIGN,
    NEGOTIATE_SEAL,
    NEGOTIATE_ESS,
    NEGOTIATE_TARGET_INFO,
    NEGOTIATE_128,
    NEGOTIATE_KEY_EXCH,
    NEGOTIATE_56,
];

fn flags_of(b: u8) -> u32 {
    FLAG_POOL
        .iter()
        .enumerate()
        .filter(|(i, _)| b & (1 << i) != 0)
        .fold(0, |f, (_, x)| f | x)
}

/// Flips the bytes a macro's tail names: (position, xor) pairs.
fn mutate(msg: &mut [u8], how: &[u8]) -> bool {
    let mut changed = false;
    for &[at, x] in how.as_chunks::<2>().0 {
        if msg.is_empty() || x == 0 {
            continue;
        }
        let i = usize::from(at) * 7 % msg.len();
        msg[i] ^= x;
        changed = true;
    }
    changed
}

pub fn run(data: &[u8]) {
    let Some((&cfg, rest)) = data.split_first() else {
        return;
    };
    SEED.with(|s| s.set(u64::from(cfg) | 0x1000));
    let mode = if cfg & 1 == 0 {
        Mode::Client
    } else {
        Mode::Server
    };
    let key = cfg & 2 != 0;
    let cached = cfg & 4 != 0;
    let computer = ["VMMATE", "MAC", "X-1_Y"][usize::from(cfg >> 3) % 3];
    let user = match (cfg >> 5) & 3 {
        0 => None,
        1 => Some("vmmate".to_string()),
        2 => Some(String::new()),
        _ => Some("Us\u{e9}r\u{7}\n".to_string()),
    };
    let domain = (cfg & 0x80 != 0).then(|| "WORKGROUP".to_string());
    let mut h = Helper::new(mode, host(key, computer), user, domain, cached);

    // the protocol state a correct helper keeps, to check its answers against
    let mut want = 0u32;
    let mut password = false;
    let mut challenge_out: Option<Challenge> = None;
    let mut key_valid = false;
    let mut kk_seen = false;

    let mut input = std::io::Cursor::new(rest);
    for _ in 0..64 {
        let raw = match read_line(&mut input) {
            Line::End => break,
            Line::TooLong => continue,
            Line::Text(t) => t,
        };
        assert!(
            raw.find('\n').is_none_or(|i| i + 1 == raw.len()),
            "read_line joined lines"
        );
        let line = raw.trim_end_matches(['\n', '\r']);
        let mut genuine = false;
        let mut expanded = false;
        let line = if let Some(m) = line.strip_prefix('\u{1}') {
            expanded = true;
            let m = m.as_bytes();
            let (&k, how) = m.split_first().unwrap_or((&0, &[]));
            match mode {
                Mode::Client => {
                    let info_name = if k & 1 != 0 { computer } else { "OTHER" };
                    let name16 = utf16le(info_name);
                    let stamp = 9u64.to_le_bytes();
                    let mut pairs: Vec<(u16, &[u8])> = vec![(AV_NB_COMPUTER, &name16)];
                    if k & 2 != 0 {
                        pairs.push((AV_TIMESTAMP, &stamp));
                    }
                    let ch = Challenge {
                        flags: flags_of(how.first().copied().unwrap_or(0xff)) | NEGOTIATE_NTLM,
                        server_challenge: [k; 8],
                        target_name: if k & 4 != 0 {
                            computer.to_lowercase()
                        } else {
                            "SRV".into()
                        },
                        target_info: if k & 8 != 0 {
                            av_pairs(&pairs)
                        } else {
                            Vec::new()
                        },
                    };
                    let mut b = challenge(&ch);
                    mutate(&mut b, how.get(1..).unwrap_or(&[]));
                    format!("TT {}", b64_encode(&b))
                }
                Mode::Server => {
                    // a genuine client of this environment answers the outstanding challenge
                    let Some(ch) = &challenge_out else { continue };
                    let cu = if k & 1 != 0 { "vmmate" } else { "" };
                    let mut c = Helper::new(
                        Mode::Client,
                        host(true, computer),
                        Some(cu.into()),
                        None,
                        true,
                    );
                    let cwant = [
                        0,
                        NEGOTIATE_SIGN,
                        NEGOTIATE_SEAL,
                        NEGOTIATE_SIGN | NEGOTIATE_SEAL,
                    ][usize::from(k >> 1 & 3)];
                    c.handle(match cwant {
                        0 => "SF",
                        NEGOTIATE_SIGN => "SF NTLMSSP_FEATURE_SIGN",
                        NEGOTIATE_SEAL => "SF NTLMSSP_FEATURE_SEAL",
                        _ => "SF NTLMSSP_FEATURE_SIGN NTLMSSP_FEATURE_SEAL",
                    });
                    c.handle("YR");
                    let reply = c.handle(&format!("TT {}", b64_encode(&challenge(ch))));
                    let Some(mut b) = arg(&reply, "KK").and_then(b64_decode) else {
                        panic!("a genuine client gave no AUTHENTICATE: {reply}");
                    };
                    genuine = !mutate(&mut b, how)
                        && !cu.is_empty()
                        && want & !cwant == 0
                        && ch.flags & NEGOTIATE_128 != 0
                        && ch.flags & cwant == cwant;
                    format!("KK {}", b64_encode(&b))
                }
            }
        } else {
            line.to_string()
        };
        let reply = h.handle(&line);
        assert!(
            !reply.is_empty() && !reply.contains(['\n', '\r']),
            "not one line: {reply:?}"
        );
        let code = reply.get(..2).unwrap_or("");
        assert!(
            reply.len() == 2 || reply.as_bytes()[2] == b' ',
            "malformed reply {reply:?}"
        );
        let allowed: &[&str] = match mode {
            Mode::Client => &["OK", "PW", "YR", "KK", "GF", "GK", "BH"],
            Mode::Server => &["OK", "TT", "AF", "NA", "GF", "GK", "BH"],
        };
        assert!(allowed.contains(&code), "{mode:?} answered {reply:?}");
        let (cmd, carg) = match line.split_once(' ') {
            Some((c, a)) => (c, Some(a.trim())),
            None => (line.trim(), None),
        };
        match code {
            "YR" => assert!(
                arg(&reply, "YR")
                    .and_then(b64_decode)
                    .and_then(|b| parse_negotiate(&b))
                    .is_some()
            ),
            "TT" => {
                let ch = arg(&reply, "TT")
                    .and_then(b64_decode)
                    .and_then(|b| parse_challenge(&b))
                    .expect("TT without a CHALLENGE");
                assert_eq!(
                    ch.flags & want,
                    want,
                    "the server's requirements are not offered"
                );
                assert!(names(&ch, computer));
                challenge_out = Some(ch);
                key_valid = false;
            }
            "KK" => {
                let a = arg(&reply, "KK")
                    .and_then(b64_decode)
                    .and_then(|b| parse_authenticate(&b))
                    .expect("KK without an AUTHENTICATE");
                assert_eq!(a.workstation, computer);
                kk_seen = true;
                // any challenge the helper parsed, the harness's, mutated or raw: the
                // local key answers only this environment, at 128 bits, without a downgrade of
                // what was asked for
                let ch = carg.and_then(b64_decode).and_then(|b| parse_challenge(&b));
                if cmd == "TT"
                    && let Some(ch) = ch
                {
                    let owf = ntowfv2(&KEY, &a.user, &a.domain);
                    let made = verify_ntlmv2(&owf, &ch.server_challenge, &a.nt_response).is_some();
                    let local = key
                        && cached
                        && !password
                        && names(&ch, computer)
                        && ch.flags & NEGOTIATE_128 != 0
                        && want & !ch.flags == 0;
                    assert_eq!(made, local, "local key use: challenge {ch:?}");
                    let stamp = av_get(&ch.target_info, AV_TIMESTAMP).is_some();
                    if stamp {
                        assert_eq!(a.lm_response, [0; 24]);
                    }
                }
            }
            "AF" => {
                assert_eq!(cmd, "KK");
                assert!(
                    key && challenge_out.is_some(),
                    "a logon with no challenge or no key"
                );
                // nobody forges the HMAC: only the harness's genuine client logs on, with a
                // response made with the local key for the outstanding 128-bit challenge
                assert!(expanded, "a forged logon: {line}");
                let ch = challenge_out.as_ref().unwrap();
                let a = carg
                    .and_then(b64_decode)
                    .and_then(|b| parse_authenticate(&b))
                    .expect("AF for an AUTHENTICATE that does not parse");
                let owf = ntowfv2(&KEY, &a.user, &a.domain);
                assert!(
                    verify_ntlmv2(&owf, &ch.server_challenge, &a.nt_response).is_some(),
                    "AF for a response the local key did not make"
                );
                assert_ne!(
                    ch.flags & NEGOTIATE_128,
                    0,
                    "a logon on a challenge without 128-bit keys"
                );
                assert!(!reply.contains(|c: char| c.is_control()));
                key_valid = true;
            }
            "GK" => {
                let k = arg(&reply, "GK").and_then(b64_decode);
                assert_eq!(k.map(|k| k.len()), Some(16));
                match mode {
                    Mode::Client => assert!(kk_seen, "a session key before any AUTHENTICATE"),
                    Mode::Server => assert!(key_valid, "a session key without a logon"),
                }
            }
            "NA" => key_valid = false,
            "GF" => assert!(arg(&reply, "GF").is_some_and(|f| u32::from_str_radix(f, 16).is_ok())),
            "PW" => assert!(cmd == "OK" && !password),
            _ => {}
        }
        if mode == Mode::Server && cmd == "KK" {
            if genuine && key {
                assert_eq!(code, "AF", "a genuine local logon was refused: {reply}");
            }
            challenge_out = None;
        }
        if mode == Mode::Server && code == "AF" {
            let f = u32::from_str_radix(arg(&h.handle("GF"), "GF").unwrap(), 16).unwrap();
            assert_eq!(f & want, want, "a logon without the required SIGN/SEAL");
        }
        match (cmd, code) {
            ("SF", "OK") => {
                want = 0;
                for f in carg.unwrap_or("").split_whitespace() {
                    match f {
                        "NTLMSSP_FEATURE_SIGN" => want |= NEGOTIATE_SIGN,
                        "NTLMSSP_FEATURE_SEAL" => want |= NEGOTIATE_SEAL,
                        _ => {}
                    }
                }
            }
            ("PW", "OK") => password = true,
            _ => {}
        }
    }
}
