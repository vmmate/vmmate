use super::*;

/// SHA-1 (FIPS 180-4), for the id derivation below only.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    let mut m = data.to_vec();
    m.push(0x80);
    while m.len() % 64 != 56 {
        m.push(0);
    }
    m.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in m.chunks(64) {
        let mut w = [0u32; 80];
        for (i, c) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a82_7999),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 20];
    for (o, v) in out.chunks_mut(4).zip(h) {
        o.copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// A parameterized WinRT interface's id: a version-5 UUID (SHA-1) of the WinRT pinterface
/// namespace {11f47ad5-7b73-42c0-abae-878b1e16adee} and the type signature in UTF-8.
fn pinterface_iid(signature: &str) -> Guid {
    let ns: [u8; 16] = 0x11f47ad5_7b73_42c0_abae_878b1e16adee_u128.to_be_bytes();
    let mut data = ns.to_vec();
    data.extend_from_slice(signature.as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&sha1(&data)[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    Guid::from_u128(u128::from_be_bytes(b))
}

#[test]
fn sha1_known_answers() {
    let hex = |d: [u8; 20]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
    assert_eq!(hex(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    assert_eq!(
        hex(sha1(b"abc")),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    let long = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    assert_eq!(hex(sha1(long)), "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
}

#[test]
fn vector_view_iid_is_derived_from_its_signature() {
    assert!(VECTOR_SIGNATURE.contains(IID_IVECTORVIEW_GENERIC));
    assert!(VECTOR_SIGNATURE.contains(VOICE_CLASS));
    assert_eq!(
        pinterface_iid(VECTOR_SIGNATURE),
        IID_IVECTORVIEW_VOICEINFORMATION
    );
    // the same rule gives the SDK's other ids of this namespace (IIterable<VoiceInformation>)
    assert_eq!(
        pinterface_iid(
            "pinterface({faa585ea-6214-4217-afda-7f46de5869b3};rc(Windows.Media.SpeechSynthesis.VoiceInformation;{b127d6a4-1291-4604-aa9c-83134083352c}))"
        ),
        Guid::from_u128(0x3c33bb52_bd98_5c8c_adee_ee8da0628efc)
    );
}

#[test]
fn the_voice_takes_the_users_language() {
    let v = voice(Some("de-DE"));
    assert_eq!(v.language, "de-DE");
    assert_eq!(v.id, VOICE_ID);
    assert_eq!(v.display_name, "VMMate Voice");
    assert_eq!(v.description, "VMMate Voice - de-DE");
    assert_eq!(v.gender, VOICE_GENDER_FEMALE);
    assert_eq!(
        language(Some("de-DE_phoneb")),
        "de-DE",
        "the sort order is dropped"
    );
    assert_eq!(language(Some("zh-Hant-TW")), "zh-Hant-TW");
}

#[test]
fn the_language_falls_back_to_en_us() {
    for l in [
        None,
        Some(""),
        Some("x"),
        Some("-US"),
        Some("en-"),
        Some("en--US"),
        Some("en US"),
        Some("é-FR"),
    ] {
        assert_eq!(language(l), FALLBACK_LANGUAGE, "{l:?}");
    }
    let long = "a".repeat(85);
    assert_eq!(language(Some(&long)), FALLBACK_LANGUAGE);
}

#[test]
fn options_keep_windows_defaults_and_ranges() {
    let mut o = Options::default();
    assert_eq!((o.volume, o.rate, o.pitch), (1.0, 1.0, 1.0));
    assert!(!o.word_boundaries && !o.sentence_boundaries);
    // Qt 6's mapping of its -1..1 pitch, 0..1 volume and -1..1 rate stays inside
    for (p, v, r) in [(0.0, 0.0, 0.5), (2.0, 1.0, 6.0), (1.5, 0.25, 3.5)] {
        assert_eq!(o.set_pitch(p), Ok(()));
        assert_eq!(o.set_volume(v), Ok(()));
        assert_eq!(o.set_rate(r), Ok(()));
        assert_eq!((o.pitch, o.volume, o.rate), (p, v, r));
    }
    let before = o;
    for bad in [-0.1, 2.1, f64::NAN, f64::INFINITY] {
        assert_eq!(o.set_pitch(bad), Err(E_INVALIDARG), "{bad}");
    }
    for bad in [-0.01, 1.01, f64::NAN] {
        assert_eq!(o.set_volume(bad), Err(E_INVALIDARG), "{bad}");
    }
    for bad in [0.49, 6.01, f64::NAN, 0.0] {
        assert_eq!(o.set_rate(bad), Err(E_INVALIDARG), "{bad}");
    }
    assert_eq!(o, before, "a refused value changes nothing");
    assert_eq!(o.set_appended_silence(1), Ok(()));
    assert_eq!(o.set_punctuation_silence(1), Ok(()));
    assert_eq!(o.set_appended_silence(2), Err(E_INVALIDARG));
    assert_eq!(o.set_punctuation_silence(-1), Err(E_INVALIDARG));
    assert_eq!((o.appended_silence, o.punctuation_silence), (1, 1));
}

#[test]
fn the_list_has_bounds() {
    assert_eq!(check_index(0, 1), Ok(()));
    assert_eq!(check_index(1, 1), Err(E_BOUNDS));
    assert_eq!(check_index(u32::MAX, 1), Err(E_BOUNDS));
    assert_eq!(many(0, 4, 1), Ok(1));
    assert_eq!(many(0, 0, 1), Ok(0));
    assert_eq!(many(1, 4, 1), Ok(0), "start at the end: nothing, S_OK");
    assert_eq!(many(2, 4, 1), Err(E_BOUNDS));
    assert_eq!(many(u32::MAX, u32::MAX, 1), Err(E_BOUNDS));
}

#[test]
fn only_our_voice_is_accepted() {
    assert!(accepts_voice(VOICE_ID));
    assert!(!accepts_voice(""));
    assert!(!accepts_voice(
        "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Speech_OneCore\\Voices\\Tokens\\MSTTS_V110_enUS_DavidM"
    ));
}

#[test]
fn synthesis_goes_to_wines_dll_never_ours() {
    let wine = "windows.media.speech.dll";
    assert_eq!(wine_dll_path(None), wine);
    assert_eq!(wine_dll_path(Some("")), wine);
    assert_eq!(wine_dll_path(Some("  ")), wine);
    let saved = "C:\\windows\\system32\\windows.media.speech.dll";
    assert_eq!(wine_dll_path(Some(saved)), saved);
    for ours in [
        "C:\\windows\\system32\\vmmate_speech.dll",
        "c:\\WINDOWS\\SYSTEM32\\VMMATE_SPEECH.DLL",
        "vmmate_speech.dll",
        "C:/windows/system32/vmmate_speech.dll",
    ] {
        assert_eq!(wine_dll_path(Some(ours)), wine, "{ours}");
    }
}
