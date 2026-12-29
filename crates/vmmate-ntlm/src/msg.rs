//! NTLMSSP messages and NTLMv2 ([MS-NLMP] 2.2 and 3.3.2): NEGOTIATE, CHALLENGE and AUTHENTICATE,
//! AV pairs, NTOWFv2, the NTLMv2/LMv2 responses and the session keys.
//! Parsers take untrusted bytes (a peer's message): every field is bounds-checked, nothing panics.

use crate::crypto::{hmac_md5, md4, rc4};

pub const NEGOTIATE_UNICODE: u32 = 0x0000_0001;
pub const NEGOTIATE_OEM: u32 = 0x0000_0002;
pub const REQUEST_TARGET: u32 = 0x0000_0004;
pub const NEGOTIATE_SIGN: u32 = 0x0000_0010;
pub const NEGOTIATE_SEAL: u32 = 0x0000_0020;
pub const NEGOTIATE_NTLM: u32 = 0x0000_0200;
pub const NEGOTIATE_ALWAYS_SIGN: u32 = 0x0000_8000;
pub const TARGET_TYPE_SERVER: u32 = 0x0002_0000;
pub const NEGOTIATE_ESS: u32 = 0x0008_0000;
pub const NEGOTIATE_TARGET_INFO: u32 = 0x0080_0000;
pub const NEGOTIATE_128: u32 = 0x2000_0000;
pub const NEGOTIATE_KEY_EXCH: u32 = 0x4000_0000;
pub const NEGOTIATE_56: u32 = 0x8000_0000;

/// The flags both sides may agree on (everything else this implementation never sets).
pub const NEGOTIABLE: u32 = NEGOTIATE_UNICODE
    | NEGOTIATE_OEM
    | NEGOTIATE_SIGN
    | NEGOTIATE_SEAL
    | NEGOTIATE_NTLM
    | NEGOTIATE_ALWAYS_SIGN
    | NEGOTIATE_ESS
    | NEGOTIATE_128
    | NEGOTIATE_KEY_EXCH
    | NEGOTIATE_56;

const SIGNATURE: &[u8; 8] = b"NTLMSSP\0";
/// The largest message msv1_0 passes (NTLM_MAX_BUF); anything larger is refused.
pub const MAX_MESSAGE: usize = 1904;

pub const AV_EOL: u16 = 0;
pub const AV_NB_COMPUTER: u16 = 1;
pub const AV_NB_DOMAIN: u16 = 2;
pub const AV_DNS_COMPUTER: u16 = 3;
pub const AV_DNS_DOMAIN: u16 = 4;
pub const AV_TIMESTAMP: u16 = 7;

pub fn utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn from_utf16le(b: &[u8]) -> String {
    let u: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16_lossy(&u)
}

/// A string field in the message's character set.
pub fn encode_str(s: &str, unicode: bool) -> Vec<u8> {
    if unicode {
        utf16le(s)
    } else {
        s.as_bytes().to_vec()
    }
}

fn decode_str(b: &[u8], unicode: bool) -> String {
    if unicode {
        from_utf16le(b)
    } else {
        String::from_utf8_lossy(b).into_owned()
    }
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

/// The payload a length/max-length/offset field at `field` points to.
fn field(b: &[u8], at: usize) -> Option<&[u8]> {
    let len = u16_at(b, at)? as usize;
    let off = u32_at(b, at + 4)? as usize;
    if len == 0 {
        return Some(&[]);
    }
    b.get(off..off.checked_add(len)?)
}

fn header(b: &[u8], kind: u32) -> Option<()> {
    (b.len() <= MAX_MESSAGE && b.get(..8)? == SIGNATURE && u32_at(b, 8)? == kind).then_some(())
}

/// A message under construction: a fixed header, then the payload its fields point into.
struct Builder {
    head: Vec<u8>,
    payload: Vec<u8>,
    fixed: usize,
}

impl Builder {
    fn new(kind: u32, fixed: usize) -> Builder {
        let mut head = Vec::with_capacity(fixed);
        head.extend_from_slice(SIGNATURE);
        head.extend_from_slice(&kind.to_le_bytes());
        Builder {
            head,
            payload: Vec::new(),
            fixed,
        }
    }
    fn u32(&mut self, v: u32) {
        self.head.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, v: &[u8]) {
        self.head.extend_from_slice(v);
    }
    fn field(&mut self, data: &[u8]) {
        let off = if data.is_empty() {
            0
        } else {
            self.fixed + self.payload.len()
        };
        self.head
            .extend_from_slice(&(data.len() as u16).to_le_bytes());
        self.head
            .extend_from_slice(&(data.len() as u16).to_le_bytes());
        self.head.extend_from_slice(&(off as u32).to_le_bytes());
        self.payload.extend_from_slice(data);
    }
    fn finish(mut self) -> Vec<u8> {
        debug_assert_eq!(self.head.len(), self.fixed);
        self.head.append(&mut self.payload);
        self.head
    }
}

/// NEGOTIATE_MESSAGE (2.2.1.1), no domain/workstation and no version.
pub fn negotiate(flags: u32) -> Vec<u8> {
    let mut b = Builder::new(1, 32);
    b.u32(flags);
    b.field(&[]);
    b.field(&[]);
    b.finish()
}

/// The flags of a NEGOTIATE_MESSAGE.
pub fn parse_negotiate(b: &[u8]) -> Option<u32> {
    header(b, 1)?;
    u32_at(b, 12)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub flags: u32,
    pub server_challenge: [u8; 8],
    pub target_name: String,
    pub target_info: Vec<u8>,
}

/// CHALLENGE_MESSAGE (2.2.1.2), no version.
pub fn challenge(c: &Challenge) -> Vec<u8> {
    let unicode = c.flags & NEGOTIATE_UNICODE != 0;
    let mut b = Builder::new(2, 48);
    b.field(&encode_str(&c.target_name, unicode));
    b.u32(c.flags);
    b.bytes(&c.server_challenge);
    b.bytes(&[0; 8]);
    b.field(&c.target_info);
    b.finish()
}

pub fn parse_challenge(b: &[u8]) -> Option<Challenge> {
    header(b, 2)?;
    let flags = u32_at(b, 20)?;
    let unicode = flags & NEGOTIATE_UNICODE != 0;
    let target_info = if flags & NEGOTIATE_TARGET_INFO != 0 {
        field(b, 40)?.to_vec()
    } else {
        Vec::new()
    };
    Some(Challenge {
        flags,
        server_challenge: b.get(24..32)?.try_into().ok()?,
        target_name: decode_str(field(b, 12)?, unicode),
        target_info,
    })
}

/// AV pairs (2.2.2.1) from (id, value), with the MsvAvEOL terminator.
pub fn av_pairs(pairs: &[(u16, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (id, v) in pairs {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&(v.len() as u16).to_le_bytes());
        out.extend_from_slice(v);
    }
    out.extend_from_slice(&[0; 4]);
    out
}

/// The value of AV pair `id` in `info`, when the list is well formed up to it.
pub fn av_get(info: &[u8], id: u16) -> Option<&[u8]> {
    let mut at = 0;
    loop {
        let kind = u16_at(info, at)?;
        let len = u16_at(info, at + 2)? as usize;
        if kind == AV_EOL {
            return None;
        }
        let v = info.get(at + 4..at + 4 + len)?;
        if kind == id {
            return Some(v);
        }
        at += 4 + len;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authenticate {
    pub flags: u32,
    pub lm_response: Vec<u8>,
    pub nt_response: Vec<u8>,
    pub domain: String,
    pub user: String,
    pub workstation: String,
    pub encrypted_session_key: Vec<u8>,
}

/// AUTHENTICATE_MESSAGE (2.2.1.3), no version and no MIC.
pub fn authenticate(a: &Authenticate) -> Vec<u8> {
    let unicode = a.flags & NEGOTIATE_UNICODE != 0;
    let mut b = Builder::new(3, 64);
    b.field(&a.lm_response);
    b.field(&a.nt_response);
    b.field(&encode_str(&a.domain, unicode));
    b.field(&encode_str(&a.user, unicode));
    b.field(&encode_str(&a.workstation, unicode));
    b.field(&a.encrypted_session_key);
    b.u32(a.flags);
    b.finish()
}

pub fn parse_authenticate(b: &[u8]) -> Option<Authenticate> {
    header(b, 3)?;
    let flags = u32_at(b, 60)?;
    let unicode = flags & NEGOTIATE_UNICODE != 0;
    Some(Authenticate {
        flags,
        lm_response: field(b, 12)?.to_vec(),
        nt_response: field(b, 20)?.to_vec(),
        domain: decode_str(field(b, 28)?, unicode),
        user: decode_str(field(b, 36)?, unicode),
        workstation: decode_str(field(b, 44)?, unicode),
        encrypted_session_key: field(b, 52)?.to_vec(),
    })
}

/// NTOWFv2 (3.3.2) from the NT hash (NTOWFv1, MD4 of the UTF-16LE password).
pub fn ntowfv2(nt_hash: &[u8; 16], user: &str, domain: &str) -> [u8; 16] {
    hmac_md5(nt_hash, &[&utf16le(&(user.to_uppercase() + domain))])
}

/// NTOWFv1: MD4 of the UTF-16LE password.
pub fn nt_hash(password: &str) -> [u8; 16] {
    md4(&utf16le(password))
}

/// The NTLMv2 temp blob (3.3.2): version, time, client challenge, the server's AV pairs.
pub fn ntlmv2_temp(time: u64, client_challenge: &[u8; 8], target_info: &[u8]) -> Vec<u8> {
    let mut t = vec![1, 1, 0, 0, 0, 0, 0, 0];
    t.extend_from_slice(&time.to_le_bytes());
    t.extend_from_slice(client_challenge);
    t.extend_from_slice(&[0; 4]);
    t.extend_from_slice(target_info);
    t.extend_from_slice(&[0; 4]);
    t
}

pub struct V2Responses {
    pub nt_response: Vec<u8>,
    pub lm_response: Vec<u8>,
    pub session_base_key: [u8; 16],
}

/// ComputeResponse for NTLMv2 (3.3.2).
pub fn ntlmv2_responses(
    owf: &[u8; 16],
    server_challenge: &[u8; 8],
    client_challenge: &[u8; 8],
    temp: &[u8],
) -> V2Responses {
    let proof = hmac_md5(owf, &[server_challenge, temp]);
    let mut nt_response = proof.to_vec();
    nt_response.extend_from_slice(temp);
    let mut lm_response = hmac_md5(owf, &[server_challenge, client_challenge]).to_vec();
    lm_response.extend_from_slice(client_challenge);
    V2Responses {
        nt_response,
        lm_response,
        session_base_key: hmac_md5(owf, &[&proof]),
    }
}

/// The server's check of an NTLMv2 response: the session base key when `nt_response` was made
/// with `owf` for `server_challenge`.
pub fn verify_ntlmv2(
    owf: &[u8; 16],
    server_challenge: &[u8; 8],
    nt_response: &[u8],
) -> Option<[u8; 16]> {
    // NTProofStr (16) + the temp blob's fixed part (28) at least
    if nt_response.len() < 16 + 28 || nt_response.len() > MAX_MESSAGE {
        return None;
    }
    let (proof, temp) = nt_response.split_at(16);
    let want = hmac_md5(owf, &[server_challenge, temp]);
    // constant time compare
    (want
        .iter()
        .zip(proof)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0)
        .then(|| hmac_md5(owf, &[&want]))
}

/// The exported session key (3.4.5.1 with NTLMv2's KXKEY = SessionBaseKey): with KEY_EXCH the
/// client's random key, sent RC4-encrypted; else the key exchange key itself.
pub fn client_session_key(flags: u32, kxkey: &[u8; 16], random: &[u8; 16]) -> ([u8; 16], Vec<u8>) {
    if flags & NEGOTIATE_KEY_EXCH != 0 {
        (*random, rc4(kxkey, random))
    } else {
        (*kxkey, Vec::new())
    }
}

/// The server's side of `client_session_key`.
pub fn server_session_key(flags: u32, kxkey: &[u8; 16], encrypted: &[u8]) -> Option<[u8; 16]> {
    if flags & NEGOTIATE_KEY_EXCH == 0 {
        return Some(*kxkey);
    }
    rc4(kxkey, encrypted).try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // [MS-NLMP] 4.2.4 (NTLMv2 Authentication): User "User", UserDom "Domain", Passwd "Password",
    // server challenge 0123456789abcdef, client challenge aa*8, time 0, AV pairs NbDomainName
    // "Domain" and NbComputerName "Server", RandomSessionKey 55*16.
    #[test]
    fn ms_nlmp_4_2_4_ntlmv2_vectors() {
        let owf = ntowfv2(&nt_hash("Password"), "User", "Domain");
        assert_eq!(owf.to_vec(), unhex("0c868a403bfd7a93a3001ef22ef02e3f"));
        let info = av_pairs(&[
            (AV_NB_DOMAIN, &utf16le("Domain")),
            (AV_NB_COMPUTER, &utf16le("Server")),
        ]);
        let sc: [u8; 8] = unhex("0123456789abcdef").try_into().unwrap();
        let cc = [0xaa; 8];
        let temp = ntlmv2_temp(0, &cc, &info);
        let r = ntlmv2_responses(&owf, &sc, &cc, &temp);
        assert_eq!(
            r.lm_response,
            unhex("86c35097ac9cec102554764a57cccc19aaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            r.nt_response[..16].to_vec(),
            unhex("68cd0ab851e51c96aabc927bebef6a1c")
        );
        assert_eq!(
            r.session_base_key.to_vec(),
            unhex("8de40ccadbc14a82f15cb0ad0de95ca3")
        );
        let (exported, enc) =
            client_session_key(NEGOTIATE_KEY_EXCH, &r.session_base_key, &[0x55; 16]);
        assert_eq!(exported, [0x55; 16]);
        assert_eq!(enc, unhex("c5dad2544fc9799094ce1ce90bc9d03e"));
        assert_eq!(
            server_session_key(NEGOTIATE_KEY_EXCH, &r.session_base_key, &enc),
            Some([0x55; 16])
        );
        assert_eq!(
            verify_ntlmv2(&owf, &sc, &r.nt_response),
            Some(r.session_base_key)
        );
        let mut bad = r.nt_response.clone();
        bad[20] ^= 1;
        assert_eq!(verify_ntlmv2(&owf, &sc, &bad), None);
    }

    #[test]
    fn messages_round_trip() {
        let n = negotiate(NEGOTIATE_UNICODE | NEGOTIATE_SIGN);
        assert_eq!(
            parse_negotiate(&n),
            Some(NEGOTIATE_UNICODE | NEGOTIATE_SIGN)
        );
        assert_eq!(n[12], 0x11);
        for unicode in [0, NEGOTIATE_UNICODE] {
            let c = Challenge {
                flags: unicode | NEGOTIATE_TARGET_INFO | NEGOTIATE_ESS,
                server_challenge: [1, 2, 3, 4, 5, 6, 7, 8],
                target_name: "HOST".into(),
                target_info: av_pairs(&[(AV_NB_COMPUTER, &utf16le("HOST"))]),
            };
            assert_eq!(parse_challenge(&challenge(&c)), Some(c.clone()));
            let a = Authenticate {
                flags: unicode | NEGOTIATE_KEY_EXCH,
                lm_response: vec![1; 24],
                nt_response: vec![2; 60],
                domain: "DOM".into(),
                user: "üser".into(),
                workstation: "WS".into(),
                encrypted_session_key: vec![3; 16],
            };
            assert_eq!(parse_authenticate(&authenticate(&a)), Some(a));
        }
        assert_eq!(
            av_get(&av_pairs(&[(AV_TIMESTAMP, &[9; 8])]), AV_TIMESTAMP),
            Some(&[9u8; 8][..])
        );
        assert_eq!(av_get(&av_pairs(&[]), AV_TIMESTAMP), None);
    }

    // The fake server's CHALLENGE in Wine's secur32 ntlm.c test parses (no version, target info).
    #[test]
    fn wine_test_challenge_parses() {
        let mut b = Vec::new();
        b.extend_from_slice(b"NTLMSSP\0");
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(&[16, 0, 16, 0, 48, 0, 0, 0]);
        b.extend_from_slice(&0xa08a_8205u32.to_le_bytes());
        b.extend_from_slice(&[0xb5, 0x60, 0x8e, 0x95, 0xb5, 0x3c, 0xee, 0x03]);
        b.extend_from_slice(&[0; 8]);
        b.extend_from_slice(&[84, 0, 84, 0, 64, 0, 0, 0]);
        b.extend_from_slice(&utf16le("CASINO01"));
        b.extend_from_slice(&utf16le(
            "\u{2}\u{10}CASINO01\u{1}\u{10}CASINO01\u{4}\u{10}casino01\u{3}\u{10}casino01\0\0",
        ));
        let c = parse_challenge(&b).unwrap();
        assert_eq!(c.target_name, "CASINO01");
        assert_eq!(
            av_get(&c.target_info, AV_NB_COMPUTER),
            Some(&utf16le("CASINO01")[..])
        );
    }

    // Untrusted input: truncations and random mutations of valid messages never panic.
    #[test]
    fn parsers_never_panic_on_mutations() {
        let a = authenticate(&Authenticate {
            flags: NEGOTIATE_UNICODE,
            lm_response: vec![1; 24],
            nt_response: vec![2; 80],
            domain: "D".into(),
            user: "U".into(),
            workstation: "W".into(),
            encrypted_session_key: vec![3; 16],
        });
        let c = challenge(&Challenge {
            flags: NEGOTIATE_UNICODE | NEGOTIATE_TARGET_INFO,
            server_challenge: [0; 8],
            target_name: "T".into(),
            target_info: av_pairs(&[(AV_NB_COMPUTER, &utf16le("T"))]),
        });
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for base in [a, c, negotiate(7)] {
            for n in 0..base.len() {
                let _ = (
                    parse_authenticate(&base[..n]),
                    parse_challenge(&base[..n]),
                    parse_negotiate(&base[..n]),
                );
            }
            for _ in 0..20_000 {
                let mut m = base.clone();
                for _ in 0..1 + rnd() % 4 {
                    let i = (rnd() as usize) % m.len();
                    m[i] = rnd() as u8;
                }
                let _ = (
                    parse_authenticate(&m),
                    parse_challenge(&m),
                    parse_negotiate(&m),
                );
                if let Some(ch) = parse_challenge(&m) {
                    let _ = (
                        av_get(&ch.target_info, AV_TIMESTAMP),
                        av_get(&m, AV_NB_COMPUTER),
                    );
                }
                let _ = verify_ntlmv2(&[0; 16], &[0; 8], &m);
            }
        }
    }
}
