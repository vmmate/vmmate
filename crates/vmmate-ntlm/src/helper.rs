//! The helper's line protocol, as Wine's msv1_0 (dlls/msv1_0/main.c) speaks it to `ntlm_auth`:
//! one command line in, one reply line out.
//!
//! Client (`--helper-protocol=ntlmssp-client-1`):
//!   `PW <b64 password>` -> `OK`; `OK` -> `OK` (local credentials) or `PW` (none: send a password);
//!   `SF <features>` -> `OK`; `YR` -> `YR <b64 NEGOTIATE>`; `TT <b64 CHALLENGE>` -> `KK <b64 AUTHENTICATE>`;
//!   `GF` -> `GF <hex flags>`; `GK` -> `GK <b64 session key>`.
//! Server (`--helper-protocol=squid-2.5-ntlmssp`):
//!   `SF <features>` -> `OK`; `YR <b64 NEGOTIATE>` -> `TT <b64 CHALLENGE>`;
//!   `KK <b64 AUTHENTICATE>` -> `AF <domain>\<user>` or `NA <reason>`; `GF`, `GK` as above.
//! Anything else (or a malformed message) gets `BH <reason>`.
//!
//! Accounts: Wine has no account database. The one logon this helper's server side accepts is the local
//! logon: the Windows user of this prefix (vmmate's profile "vmmate", engine patch 0121), whose credential is a
//! random per-prefix key (`$WINEPREFIX/.vmmate-ntlm-key`, mode 0600) instead of a password. A client with no
//! explicit password (msv1_0's `--use-cached-creds`: the logged-on user) answers with that key, and a server
//! accepts any response made with it: only a process that can read the prefix's key (this Mac user's processes
//! in this prefix) can make one. Another Mac user or another machine cannot, so it cannot log on (Windows refuses
//! blank passwords over the network for the same reason). Explicit passwords are used as given (the client side
//! of a logon to a real server). Nothing of the Mac reaches the messages: the computer name is the environment's
//! VMMATE_HOSTNAME (engine patch 0141), never the Mac's host name or user.

use crate::msg::*;

/// What the helper takes from its host (injected so tests are deterministic).
pub struct Host {
    /// The local logon's NT hash: MD4 of the per-prefix key; None when the key is unavailable.
    pub local_key: Option<[u8; 16]>,
    /// NetBIOS computer name (upper case).
    pub computer: String,
    /// Current time as a Windows FILETIME.
    pub now: fn() -> u64,
    /// Fills a buffer with random bytes.
    pub random: fn(&mut [u8]),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Client,
    Server,
}

pub struct Helper {
    mode: Mode,
    host: Host,
    user: String,
    domain: String,
    cached: bool,
    password: Option<String>,
    want: u32,
    sent_flags: u32,
    challenge: Option<Challenge>,
    flags: u32,
    session_key: Option<[u8; 16]>,
}

/// The longest command line accepted: above any message msv1_0 sends (3 * NTLM_MAX_BUF + 64).
pub const MAX_LINE: usize = 8192;

/// One input line.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    /// A line (with its newline when it had one).
    Text(String),
    /// Longer than MAX_LINE: read and dropped up to its newline, never held in memory.
    TooLong,
    /// End of input (msv1_0 closed the pipe) or a read error.
    End,
}

/// Reads one line, never buffering more than MAX_LINE + 1 bytes of it.
pub fn read_line(r: &mut impl std::io::BufRead) -> Line {
    use std::io::{BufRead, Read};
    let mut buf = Vec::new();
    match r
        .by_ref()
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', &mut buf)
    {
        Ok(0) | Err(_) => return Line::End,
        Ok(_) => {}
    }
    if buf.ends_with(b"\n") || buf.len() <= MAX_LINE {
        return Line::Text(String::from_utf8_lossy(&buf).into_owned());
    }
    loop {
        buf.clear();
        match r.by_ref().take(MAX_LINE as u64).read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return Line::TooLong,
            Ok(_) if buf.ends_with(b"\n") => return Line::TooLong,
            Ok(_) => {}
        }
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(B64[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for ch in s.bytes() {
        let v = B64.iter().position(|&b| b == ch)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

const CLIENT_BASE: u32 = NEGOTIATE_UNICODE
    | NEGOTIATE_OEM
    | REQUEST_TARGET
    | NEGOTIATE_NTLM
    | NEGOTIATE_ALWAYS_SIGN
    | NEGOTIATE_ESS
    | NEGOTIATE_128
    | NEGOTIATE_KEY_EXCH
    | NEGOTIATE_56;

impl Helper {
    pub fn new(
        mode: Mode,
        host: Host,
        user: Option<String>,
        domain: Option<String>,
        cached: bool,
    ) -> Helper {
        Helper {
            mode,
            user: user.unwrap_or_default(),
            domain: domain.unwrap_or_default(),
            cached,
            host,
            password: None,
            want: 0,
            sent_flags: 0,
            challenge: None,
            flags: 0,
            session_key: None,
        }
    }

    /// One command line (without its newline) to one reply line.
    pub fn handle(&mut self, line: &str) -> String {
        let (cmd, arg) = match line.split_once(' ') {
            Some((c, a)) => (c, Some(a.trim())),
            None => (line.trim(), None),
        };
        match (self.mode, cmd) {
            (_, "SF") => {
                self.want = 0;
                for f in arg.unwrap_or("").split_whitespace() {
                    match f {
                        "NTLMSSP_FEATURE_SIGN" => self.want |= NEGOTIATE_SIGN,
                        "NTLMSSP_FEATURE_SEAL" => self.want |= NEGOTIATE_SEAL,
                        _ => {}
                    }
                }
                "OK".into()
            }
            (_, "GF") => format!("GF {:x}", self.flags),
            (_, "GK") => match self.session_key {
                Some(k) => format!("GK {}", b64_encode(&k)),
                None => "BH No session key".into(),
            },
            (Mode::Client, "PW") => match arg.and_then(b64_decode) {
                Some(pw) => {
                    let pw = pw.split(|&b| b == 0).next().unwrap_or(&[]);
                    self.password = Some(String::from_utf8_lossy(pw).into_owned());
                    "OK".into()
                }
                None => "BH Bad password encoding".into(),
            },
            (Mode::Client, "OK") => {
                if self.password.is_some() || (self.cached && self.host.local_key.is_some()) {
                    "OK".into()
                } else {
                    "PW".into()
                }
            }
            (Mode::Client, "YR") => {
                self.sent_flags = CLIENT_BASE | self.want;
                format!("YR {}", b64_encode(&negotiate(self.sent_flags)))
            }
            (Mode::Client, "TT") => self.client_authenticate(arg),
            (Mode::Server, "YR") => self.server_challenge(arg),
            (Mode::Server, "KK") => self.server_verify(arg),
            _ => "BH Unknown command".into(),
        }
    }

    fn client_authenticate(&mut self, arg: Option<&str>) -> String {
        let Some(ch) = arg.and_then(b64_decode).and_then(|b| parse_challenge(&b)) else {
            return "BH Bad challenge".into();
        };
        let sent = if self.sent_flags == 0 {
            CLIENT_BASE | self.want
        } else {
            self.sent_flags
        };
        let mut flags = ch.flags & sent & NEGOTIABLE & !(NEGOTIATE_UNICODE | NEGOTIATE_OEM);
        flags |= if ch.flags & NEGOTIATE_UNICODE != 0 {
            NEGOTIATE_UNICODE
        } else {
            NEGOTIATE_OEM
        };
        flags |= ch.flags & NEGOTIATE_TARGET_INFO;
        // The local logon's key answers only a challenge naming this environment (its computer name) that
        // keeps 128-bit keys and the SIGN/SEAL asked for: no downgrade of what was asked. The name is the
        // server's claim, not proof (docs/designs/ntlm-helper.md): only services holding this prefix's key
        // can use the response. Any other server gets the empty password, as before the key.
        let local = self.cached
            && self.local_target(&ch)
            && ch.flags & NEGOTIATE_128 != 0
            && self.want & !ch.flags == 0;
        // the credential: an explicit password, else the local logon's key
        let (hash, user, domain) = match (&self.password, self.host.local_key) {
            (Some(pw), _) => (nt_hash(pw), self.user.clone(), self.domain.clone()),
            (None, Some(key)) if local => {
                let domain = if self.domain.is_empty() {
                    self.host.computer.clone()
                } else {
                    self.domain.clone()
                };
                (key, self.user.clone(), domain)
            }
            (None, _) => (nt_hash(""), self.user.clone(), self.domain.clone()),
        };
        let owf = ntowfv2(&hash, &user, &domain);
        let info = if ch.target_info.is_empty() {
            av_pairs(&[])
        } else {
            ch.target_info.clone()
        };
        let time = av_get(&info, AV_TIMESTAMP)
            .and_then(|t| t.try_into().ok())
            .map(u64::from_le_bytes)
            .unwrap_or_else(self.host.now);
        let mut cc = [0u8; 8];
        (self.host.random)(&mut cc);
        let r = ntlmv2_responses(
            &owf,
            &ch.server_challenge,
            &cc,
            &ntlmv2_temp(time, &cc, &info),
        );
        let mut random = [0u8; 16];
        (self.host.random)(&mut random);
        let (exported, encrypted) = client_session_key(flags, &r.session_base_key, &random);
        // MS-NLMP 3.1.5.1.2: with MsvAvTimestamp in the challenge the LMv2 response is Z(24)
        let lm_response = if av_get(&info, AV_TIMESTAMP).is_some() {
            vec![0; 24]
        } else {
            r.lm_response
        };
        let msg = authenticate(&Authenticate {
            flags,
            lm_response,
            nt_response: r.nt_response,
            domain,
            user,
            workstation: self.host.computer.clone(),
            encrypted_session_key: encrypted,
        });
        self.flags = flags;
        self.session_key = Some(exported);
        format!("KK {}", b64_encode(&msg))
    }

    /// Whether a challenge names this environment: its MsvAvNbComputerName, else its target name.
    fn local_target(&self, ch: &Challenge) -> bool {
        let name = av_get(&ch.target_info, AV_NB_COMPUTER)
            .map(|v| {
                let u: Vec<u16> = v
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                String::from_utf16_lossy(&u)
            })
            .unwrap_or_else(|| ch.target_name.clone());
        name.eq_ignore_ascii_case(&self.host.computer)
    }

    fn server_challenge(&mut self, arg: Option<&str>) -> String {
        let nf = match arg {
            None | Some("") => CLIENT_BASE,
            Some(a) => match b64_decode(a).and_then(|b| parse_negotiate(&b)) {
                Some(f) => f,
                None => return "BH Bad negotiate message".into(),
            },
        };
        let mut flags = nf & NEGOTIABLE & !(NEGOTIATE_UNICODE | NEGOTIATE_OEM);
        flags |= if nf & NEGOTIATE_UNICODE != 0 {
            NEGOTIATE_UNICODE
        } else {
            NEGOTIATE_OEM
        };
        // what the server's caller requires (SF, from ASC_REQ_INTEGRITY/CONFIDENTIALITY) is offered too
        flags |= self.want | NEGOTIATE_TARGET_INFO | TARGET_TYPE_SERVER | (nf & REQUEST_TARGET);
        let mut sc = [0u8; 8];
        (self.host.random)(&mut sc);
        let name = self.host.computer.clone();
        let dns = name.to_lowercase();
        let time = (self.host.now)().to_le_bytes();
        let info = av_pairs(&[
            (AV_NB_DOMAIN, &utf16le(&name)),
            (AV_NB_COMPUTER, &utf16le(&name)),
            (AV_DNS_DOMAIN, &utf16le(&dns)),
            (AV_DNS_COMPUTER, &utf16le(&dns)),
            (AV_TIMESTAMP, &time),
        ]);
        let ch = Challenge {
            flags,
            server_challenge: sc,
            target_name: name,
            target_info: info,
        };
        let out = format!("TT {}", b64_encode(&challenge(&ch)));
        self.challenge = Some(ch);
        self.flags = 0;
        self.session_key = None;
        out
    }

    fn server_verify(&mut self, arg: Option<&str>) -> String {
        let Some(ch) = self.challenge.take() else {
            return "BH No challenge sent".into();
        };
        let Some(a) = arg
            .and_then(b64_decode)
            .and_then(|b| parse_authenticate(&b))
        else {
            return "BH Bad authenticate message".into();
        };
        let key = match self.host.local_key {
            Some(key) if !a.user.is_empty() => key,
            _ => return "NA NT_STATUS_LOGON_FAILURE".into(),
        };
        let owf = ntowfv2(&key, &a.user, &a.domain);
        let Some(base) = verify_ntlmv2(&owf, &ch.server_challenge, &a.nt_response) else {
            return "NA NT_STATUS_WRONG_PASSWORD".into();
        };
        let flags = a.flags & (ch.flags | NEGOTIATE_OEM);
        // a logon without the signing/sealing the server's caller requires is refused
        if self.want & !flags != 0 {
            return "NA NT_STATUS_ACCESS_DENIED".into();
        }
        let Some(exported) = server_session_key(flags, &base, &a.encrypted_session_key) else {
            return "BH Bad session key".into();
        };
        self.flags = flags;
        self.session_key = Some(exported);
        // the names are the peer's: no control characters reach the reply line
        let clean = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
        format!("AF {}\\{}", clean(&a.domain), clean(&a.user))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(_user: &str, key: Option<[u8; 16]>) -> Host {
        Host {
            local_key: key,
            computer: "MAC".into(),
            now: || 0x01d9_0000_0000_0000,
            random: |b| {
                for (i, x) in b.iter_mut().enumerate() {
                    *x = i as u8 * 7 + 1;
                }
            },
        }
    }

    fn arg(reply: &str, prefix: &str) -> String {
        assert!(reply.starts_with(prefix), "{reply}");
        reply[prefix.len()..].to_string()
    }

    /// The line cap holds while reading: an oversized line is dropped without being kept, and the next line
    /// is read normally.
    #[test]
    fn long_lines_are_dropped_while_reading() {
        let mut data = b"YR\n".to_vec();
        data.extend(std::iter::repeat_n(b'A', 3 * MAX_LINE + 5));
        data.extend_from_slice(b"\nGF\nPW AA==");
        let mut r = std::io::Cursor::new(data);
        assert_eq!(read_line(&mut r), Line::Text("YR\n".into()));
        assert_eq!(read_line(&mut r), Line::TooLong);
        assert_eq!(read_line(&mut r), Line::Text("GF\n".into()));
        assert_eq!(read_line(&mut r), Line::Text("PW AA==".into()));
        assert_eq!(read_line(&mut r), Line::End);
        let exact = [vec![b'B'; MAX_LINE], b"\n".to_vec()].concat();
        assert!(matches!(
            read_line(&mut std::io::Cursor::new(exact)),
            Line::Text(_)
        ));
        let mut over = std::io::Cursor::new(vec![b'C'; MAX_LINE + 1]);
        assert_eq!(read_line(&mut over), Line::TooLong);
        assert_eq!(read_line(&mut over), Line::End);
    }

    #[test]
    fn base64_round_trip() {
        for n in 0..40 {
            let d: Vec<u8> = (0..n as u8).map(|x| x.wrapping_mul(37)).collect();
            assert_eq!(b64_decode(&b64_encode(&d)).unwrap(), d);
        }
        assert_eq!(b64_encode(b"testpass"), "dGVzdHBhc3M=");
        assert_eq!(b64_decode("AA==").unwrap(), vec![0]);
        assert_eq!(b64_decode("!!"), None);
    }

    /// msv1_0's client sequence without a password: `OK` is answered `PW` when no local key exists.
    #[test]
    fn client_without_credentials_asks_for_a_password() {
        let mut c = Helper::new(
            Mode::Client,
            host("anna", None),
            Some("anna".into()),
            None,
            true,
        );
        assert_eq!(c.handle("OK"), "PW");
        assert_eq!(c.handle("PW AA=="), "OK");
        let mut c = Helper::new(
            Mode::Client,
            host("anna", Some([1; 16])),
            Some("anna".into()),
            None,
            true,
        );
        assert_eq!(c.handle("OK"), "OK");
        assert_eq!(c.handle("OK"), "OK");
    }

    /// The SIGN/SEAL features reach the NEGOTIATE flags only when asked for (Wine's
    /// testInitializeSecurityContextFlags).
    #[test]
    fn negotiate_flags_follow_features() {
        let mut c = Helper::new(Mode::Client, host("u", None), None, None, false);
        let n = b64_decode(&arg(&c.handle("YR"), "YR ")).unwrap();
        assert_eq!(
            parse_negotiate(&n).unwrap() & (NEGOTIATE_SIGN | NEGOTIATE_SEAL),
            0
        );
        assert_eq!(
            c.handle("SF NTLMSSP_FEATURE_SEAL NTLMSSP_FEATURE_SIGN"),
            "OK"
        );
        let n = b64_decode(&arg(&c.handle("YR"), "YR ")).unwrap();
        assert_eq!(n[12] & 0x30, 0x30);
    }

    /// A local logon end to end: client and server agree on flags and the exported key; another prefix's
    /// key, a password instead of the key or a tampered response is refused.
    #[test]
    fn local_logon_round_trip() {
        for features in [
            "SF",
            "SF NTLMSSP_FEATURE_SIGN",
            "SF NTLMSSP_FEATURE_SEAL NTLMSSP_FEATURE_SIGN",
        ] {
            let mut c = Helper::new(
                Mode::Client,
                host("anna", Some([9; 16])),
                Some("anna".into()),
                None,
                true,
            );
            let mut s = Helper::new(Mode::Server, host("anna", Some([9; 16])), None, None, false);
            assert_eq!(c.handle("OK"), "OK");
            c.handle(features);
            let yr = arg(&c.handle("YR"), "YR ");
            let tt = arg(&s.handle(&format!("YR {yr}")), "TT ");
            let kk = arg(&c.handle(&format!("TT {tt}")), "KK ");
            assert_eq!(s.handle(&format!("KK {kk}")), "AF MAC\\anna");
            assert_eq!(c.handle("GF"), s.handle("GF"));
            assert_eq!(c.handle("GK"), s.handle("GK"));
            assert!(c.handle("GF").contains(&format!("{:x}", c.flags)));
            assert_ne!(c.flags & NEGOTIATE_ESS, 0);
        }
        // another Mac user's key, another account, a tampered response
        let run = |password: Option<&str>, server_key: [u8; 16], tamper: bool| {
            let mut c = Helper::new(
                Mode::Client,
                host("anna", Some([9; 16])),
                Some("anna".into()),
                None,
                true,
            );
            if let Some(pw) = password {
                c.handle(&format!("PW {}", b64_encode(pw.as_bytes())));
            }
            let mut s = Helper::new(
                Mode::Server,
                host("vmmate", Some(server_key)),
                None,
                None,
                false,
            );
            c.handle("OK");
            let yr = arg(&c.handle("YR"), "YR ");
            let tt = arg(&s.handle(&format!("YR {yr}")), "TT ");
            let mut kk = b64_decode(&arg(&c.handle(&format!("TT {tt}")), "KK ")).unwrap();
            if tamper {
                let a = parse_authenticate(&kk).unwrap();
                let pos = kk
                    .windows(a.nt_response.len())
                    .position(|w| w == a.nt_response.as_slice())
                    .unwrap();
                kk[pos + 30] ^= 0x40;
            }
            s.handle(&format!("KK {}", b64_encode(&kk)))
        };
        assert!(run(None, [8; 16], false).starts_with("NA "));
        assert!(run(Some(""), [9; 16], false).starts_with("NA "));
        assert!(run(Some("guess"), [9; 16], false).starts_with("NA "));
        assert!(run(None, [9; 16], true).starts_with("NA "));
        assert_eq!(run(None, [9; 16], false), "AF MAC\\anna");
    }

    /// Wine's fake server: a CHALLENGE without SIGN/SEAL/KEY_EXCH gives flags without them (dummy
    /// signatures), and the client still answers with an AUTHENTICATE for the given account.
    #[test]
    fn fake_server_challenge() {
        let mut c = Helper::new(
            Mode::Client,
            host("anna", None),
            Some("testuser".into()),
            Some("WORKGROUP".into()),
            false,
        );
        assert_eq!(c.handle(&format!("PW {}", b64_encode(b"testpass"))), "OK");
        c.handle("YR");
        let ch = challenge(&Challenge {
            flags: 0xa08a_8205,
            server_challenge: [0xb5, 0x60, 0x8e, 0x95, 0xb5, 0x3c, 0xee, 0x03],
            target_name: "CASINO01".into(),
            target_info: av_pairs(&[(AV_NB_COMPUTER, &utf16le("CASINO01"))]),
        });
        let kk = b64_decode(&arg(&c.handle(&format!("TT {}", b64_encode(&ch))), "KK ")).unwrap();
        let a = parse_authenticate(&kk).unwrap();
        assert_eq!(
            (a.user.as_str(), a.domain.as_str()),
            ("testuser", "WORKGROUP")
        );
        assert_eq!(
            a.flags & (NEGOTIATE_SIGN | NEGOTIATE_SEAL | NEGOTIATE_KEY_EXCH),
            0
        );
        assert_ne!(a.flags & NEGOTIATE_ALWAYS_SIGN, 0);
        let owf = ntowfv2(&nt_hash("testpass"), "testuser", "WORKGROUP");
        assert!(
            verify_ntlmv2(
                &owf,
                &[0xb5, 0x60, 0x8e, 0x95, 0xb5, 0x3c, 0xee, 0x03],
                &a.nt_response
            )
            .is_some()
        );
        assert!(c.handle("GK").starts_with("GK "));
    }

    /// A challenge `computer` sends with `flags` (a timestamp in its target info when `stamp`).
    fn foreign_challenge(computer: &str, flags: u32, stamp: bool) -> String {
        let name = utf16le(computer);
        let t = 7u64.to_le_bytes();
        let mut pairs: Vec<(u16, &[u8])> = vec![(AV_NB_COMPUTER, &name)];
        if stamp {
            pairs.push((AV_TIMESTAMP, &t));
        }
        let ch = challenge(&Challenge {
            flags: flags | NEGOTIATE_UNICODE | NEGOTIATE_TARGET_INFO,
            server_challenge: [5; 8],
            target_name: computer.into(),
            target_info: av_pairs(&pairs),
        });
        format!("TT {}", b64_encode(&ch))
    }

    /// Whether a cached-credential client's AUTHENTICATE was made with (the local key, the empty password).
    fn made_with_key(features: &str, tt: &str) -> (bool, bool) {
        let mut c = Helper::new(
            Mode::Client,
            host("vmmate", Some([9; 16])),
            Some("vmmate".into()),
            None,
            true,
        );
        c.handle("OK");
        c.handle(features);
        c.handle("YR");
        let a = parse_authenticate(&b64_decode(&arg(&c.handle(tt), "KK ")).unwrap()).unwrap();
        let key = verify_ntlmv2(
            &ntowfv2(&[9; 16], &a.user, &a.domain),
            &[5; 8],
            &a.nt_response,
        )
        .is_some();
        let empty = verify_ntlmv2(
            &ntowfv2(&nt_hash(""), &a.user, &a.domain),
            &[5; 8],
            &a.nt_response,
        )
        .is_some();
        (key, empty)
    }

    /// The local key answers only this environment's challenges with 128-bit keys and the asked-for
    /// SIGN/SEAL (no relay to, or downgrade by, another server).
    #[test]
    fn local_key_only_for_this_environment() {
        let strong = NEGOTIATE_128
            | NEGOTIATE_56
            | NEGOTIATE_KEY_EXCH
            | NEGOTIATE_ESS
            | NEGOTIATE_SIGN
            | NEGOTIATE_SEAL;
        assert_eq!(
            made_with_key("SF", &foreign_challenge("MAC", strong, false)),
            (true, false)
        );
        assert_eq!(
            made_with_key("SF", &foreign_challenge("mac", strong, false)),
            (true, false)
        );
        assert_eq!(
            made_with_key("SF", &foreign_challenge("EVIL", strong, false)),
            (false, true)
        );
        assert_eq!(
            made_with_key(
                "SF",
                &foreign_challenge("MAC", strong & !NEGOTIATE_128, false)
            ),
            (false, true)
        );
        let seal = "SF NTLMSSP_FEATURE_SEAL";
        assert_eq!(
            made_with_key(seal, &foreign_challenge("MAC", strong, false)),
            (true, false)
        );
        assert_eq!(
            made_with_key(
                seal,
                &foreign_challenge("MAC", strong & !NEGOTIATE_SEAL, false)
            ),
            (false, true)
        );
    }

    /// MS-NLMP 3.1.5.1.2: a challenge with MsvAvTimestamp gets an all-zero LMv2 response.
    #[test]
    fn lmv2_is_zero_with_a_timestamp() {
        for stamp in [false, true] {
            let mut c = Helper::new(Mode::Client, host("u", None), Some("u".into()), None, false);
            c.handle("PW eA==");
            let tt = foreign_challenge("SRV", NEGOTIATE_128, stamp);
            let a = parse_authenticate(&b64_decode(&arg(&c.handle(&tt), "KK ")).unwrap()).unwrap();
            assert_eq!(a.lm_response.len(), 24);
            assert_eq!(a.lm_response.iter().all(|&b| b == 0), stamp);
        }
    }

    /// A server whose caller requires sealing refuses a logon without it; the AF reply carries no control
    /// characters from the peer's names.
    #[test]
    fn server_requirements_and_clean_names() {
        let run = |server_sf: &str, client_sf: &str, user: &str| {
            let mut c = Helper::new(
                Mode::Client,
                host("x", Some([9; 16])),
                Some(user.into()),
                None,
                true,
            );
            let mut s = Helper::new(Mode::Server, host("x", Some([9; 16])), None, None, false);
            s.handle(server_sf);
            c.handle("OK");
            c.handle(client_sf);
            let yr = arg(&c.handle("YR"), "YR ");
            let tt = arg(&s.handle(&format!("YR {yr}")), "TT ");
            let kk = arg(&c.handle(&format!("TT {tt}")), "KK ");
            s.handle(&format!("KK {kk}"))
        };
        assert_eq!(
            run(
                "SF NTLMSSP_FEATURE_SEAL",
                "SF NTLMSSP_FEATURE_SEAL",
                "vmmate"
            ),
            "AF MAC\\vmmate"
        );
        assert!(run("SF NTLMSSP_FEATURE_SEAL", "SF", "vmmate").starts_with("NA "));
        assert_eq!(run("SF", "SF", "vm\nma\u{7}te"), "AF MAC\\vmmate");
    }

    #[test]
    fn bad_input_gets_bh() {
        let mut s = Helper::new(Mode::Server, host("u", Some([1; 16])), None, None, false);
        assert!(s.handle("KK AAAA").starts_with("BH "));
        assert!(s.handle("YR !!!").starts_with("BH "));
        assert!(s.handle("XX").starts_with("BH "));
        assert!(s.handle("GK").starts_with("BH "));
        let mut c = Helper::new(Mode::Client, host("u", None), None, None, false);
        assert!(c.handle("TT AAAA").starts_with("BH "));
        assert!(c.handle("KK AAAA").starts_with("BH "));
        assert_eq!(c.handle(""), "BH Unknown command");
    }
}
