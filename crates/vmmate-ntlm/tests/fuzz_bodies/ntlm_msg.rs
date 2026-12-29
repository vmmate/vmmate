// The ntlm_msg fuzz entry point, shared by fuzz_targets/ntlm_msg.rs (libFuzzer) and
// tests/fuzz_bodies/main.rs (the host driver over fixed seeds), so both run the same code.
// The bytes are a peer's NTLMSSP message (a server's CHALLENGE, or a client's AUTHENTICATE in
// server mode): docs/designs/ntlm-helper.md calls them untrusted.
use vmmate_ntlm::msg::*;

const AV_IDS: [u16; 10] = [0, 1, 2, 3, 4, 5, 6, 7, 9, 0xffff];

fn inside(outer: &[u8], inner: &[u8]) -> bool {
    let (o, i) = (outer.as_ptr() as usize, inner.as_ptr() as usize);
    inner.is_empty() || (i >= o && i + inner.len() <= o + outer.len())
}

/// AV pair values lie inside the list they came from.
fn check_av(info: &[u8]) {
    for id in AV_IDS {
        if let Some(v) = av_get(info, id) {
            assert!(id != AV_EOL, "an EOL value");
            assert!(inside(info, v), "av_get value outside the list");
        }
    }
}

pub fn run(data: &[u8]) {
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    let neg = parse_negotiate(rest);
    let ch = parse_challenge(rest);
    let au = parse_authenticate(rest);
    if rest.len() > MAX_MESSAGE {
        assert!(
            neg.is_none() && ch.is_none() && au.is_none(),
            "oversized message parsed"
        );
    }
    check_av(rest);
    if let Some(f) = neg {
        assert_eq!(parse_negotiate(&negotiate(f)), Some(f));
    }
    if let Some(c) = &ch {
        check_av(&c.target_info);
        if c.flags & NEGOTIATE_TARGET_INFO == 0 {
            assert!(c.target_info.is_empty());
        }
        // what we parsed encodes to a message that parses to the same values
        let enc = challenge(c);
        if enc.len() <= MAX_MESSAGE {
            assert_eq!(
                parse_challenge(&enc).as_ref(),
                Some(c),
                "challenge round trip"
            );
        }
    }
    if let Some(a) = &au {
        // the decoded strings re-encode exactly (lossy decoding happened once, at the parse)
        let enc = authenticate(a);
        if enc.len() <= MAX_MESSAGE {
            assert_eq!(
                parse_authenticate(&enc).as_ref(),
                Some(a),
                "authenticate round trip"
            );
        }
        // the server's checks on the peer's fields
        let key = [sel; 16];
        let owf = ntowfv2(&key, &a.user, &a.domain);
        if verify_ntlmv2(&owf, &[sel; 8], &a.nt_response).is_some() {
            assert!(a.nt_response.len() >= 44 && a.nt_response.len() <= MAX_MESSAGE);
        }
        match server_session_key(a.flags, &key, &a.encrypted_session_key) {
            Some(_) => {
                assert!(a.flags & NEGOTIATE_KEY_EXCH == 0 || a.encrypted_session_key.len() == 16)
            }
            None => {
                assert!(a.flags & NEGOTIATE_KEY_EXCH != 0 && a.encrypted_session_key.len() != 16)
            }
        }
    }
    if sel & 1 == 0 {
        return;
    }
    // A genuine NTLMv2 exchange built from the bytes: it verifies, the keys agree, and any
    // change to the response is refused.
    let (head, tail) = rest.split_at(rest.len().min(41));
    let mut h = [0u8; 41];
    h[..head.len()].copy_from_slice(head);
    let sc: [u8; 8] = h[0..8].try_into().unwrap();
    let cc: [u8; 8] = h[8..16].try_into().unwrap();
    let rnd: [u8; 16] = h[16..32].try_into().unwrap();
    let time = u64::from_le_bytes(h[32..40].try_into().unwrap());
    let flip = h[40];
    let split = tail.len().min(usize::from(sel >> 1) % 24);
    let (names, info) = tail.split_at(split);
    let text = String::from_utf8_lossy(names);
    let (user, domain) = text.split_at(
        text.char_indices()
            .nth(text.chars().count() / 2)
            .map_or(text.len(), |(i, _)| i),
    );
    let info = &info[..info.len().min(MAX_MESSAGE - 200)];
    let owf = ntowfv2(&nt_hash(&text), user, domain);
    let temp = ntlmv2_temp(time, &cc, info);
    let r = ntlmv2_responses(&owf, &sc, &cc, &temp);
    assert_eq!(r.lm_response.len(), 24);
    assert_eq!(r.nt_response.len(), 16 + temp.len());
    assert_eq!(
        verify_ntlmv2(&owf, &sc, &r.nt_response),
        Some(r.session_base_key)
    );
    let mut bad = r.nt_response.clone();
    let i = usize::from(flip) * 7 % bad.len();
    bad[i] ^= 1 << (flip % 8);
    assert_eq!(
        verify_ntlmv2(&owf, &sc, &bad),
        None,
        "a changed response verified"
    );
    let mut other = sc;
    other[usize::from(flip) % 8] ^= 0x80;
    assert_eq!(
        verify_ntlmv2(&owf, &other, &r.nt_response),
        None,
        "another challenge verified"
    );
    for flags in [0, NEGOTIATE_KEY_EXCH] {
        let (exported, enc) = client_session_key(flags, &r.session_base_key, &rnd);
        assert_eq!(
            server_session_key(flags, &r.session_base_key, &enc),
            Some(exported)
        );
    }
    let a = Authenticate {
        flags: u32::from_le_bytes([sel, flip, h[0], h[1]]),
        lm_response: r.lm_response,
        nt_response: r.nt_response,
        domain: domain.into(),
        user: user.into(),
        workstation: String::new(),
        encrypted_session_key: rnd.to_vec(),
    };
    let m = authenticate(&a);
    if m.len() <= MAX_MESSAGE {
        assert_eq!(parse_authenticate(&m), Some(a));
    }
}
