//! vmmate-speech: `Windows.Media.SpeechSynthesis.SpeechSynthesizer` with one silent but
//! well-formed voice (docs/designs/winrt-classes.md).
//!
//! Qt 6's winrt text-to-speech engine (Stellarium 26.3, every Qt 6 app with QtTextToSpeech)
//! activates the synthesizer, then reads `get_Voice`'s VoiceInformation without checking the
//! HRESULT, then `ISpeechSynthesizer2::get_Options` (a Q_ASSERT only, so no check in release
//! builds) and sets the boundary metadata, pitch, volume and rate on it. Wine's
//! windows.media.speech stubs `get_Voice`, `DefaultVoice` and `get_Options` (E_NOTIMPL, NULL) and
//! lists no voice, so the app reads through NULL and crashes. On Windows a stock
//! install always has at least one voice. Here: the synthesizer, its options (Options, Options2,
//! Options3 with the documented ranges), one voice in the user's language and the voice list
//! (`IInstalledVoicesStatic`). Synthesis goes to Wine's own synthesizer (its windows.media.speech.dll,
//! loaded at run time from the registration winclasses.rs saved), so an app that speaks gets what
//! it gets from Wine; E_NOTIMPL only when Wine's DLL cannot be loaded. A voice that speaks through
//! the Mac is a follow-up with its own boundary plan (the design note in docs/designs/winrt-classes.md).
//!
//! This module is the host-testable part: ids, names, option ranges, the voice's fields and the
//! list's bounds. The COM objects and the exports (`DllGetActivationFactory`, `DllCanUnloadNow`)
//! are in `win`.

pub type Hresult = i32;

pub const S_OK: Hresult = 0;
pub const S_FALSE: Hresult = 1;
pub const E_NOTIMPL: Hresult = 0x8000_4001_u32 as i32;
pub const E_NOINTERFACE: Hresult = 0x8000_4002_u32 as i32;
pub const E_POINTER: Hresult = 0x8000_4003_u32 as i32;
pub const E_FAIL: Hresult = 0x8000_4005_u32 as i32;
pub const E_BOUNDS: Hresult = 0x8000_000B_u32 as i32;
pub const RO_E_CLOSED: Hresult = 0x8000_0013_u32 as i32;
pub const E_OUTOFMEMORY: Hresult = 0x8007_000E_u32 as i32;
pub const E_INVALIDARG: Hresult = 0x8007_0057_u32 as i32;
pub const CLASS_E_CLASSNOTAVAILABLE: Hresult = 0x8004_0111_u32 as i32;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Guid {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

impl Guid {
    pub const fn from_u128(v: u128) -> Self {
        Self {
            d1: (v >> 96) as u32,
            d2: (v >> 80) as u16,
            d3: (v >> 64) as u16,
            d4: (v as u64).to_be_bytes(),
        }
    }
}

macro_rules! iids {
    ($($(#[$doc:meta])* $name:ident = $v:literal;)*) => { $($(#[$doc])* pub const $name: Guid = Guid::from_u128($v);)* };
}

// The Windows SDK metadata's ids (windows-rs 0.62 Windows::Media::SpeechSynthesis, Foundation).
iids! {
    IID_IUNKNOWN = 0x00000000_0000_0000_c000_000000000046;
    IID_IINSPECTABLE = 0xaf86e2e0_b12d_4c6a_9c5a_d7aa65101e90;
    IID_IAGILEOBJECT = 0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90;
    IID_IACTIVATIONFACTORY = 0x00000035_0000_0000_c000_000000000046;
    IID_ICLOSABLE = 0x30d5a829_7fa4_4026_83bb_d75bae4ea99e;
    IID_ISPEECHSYNTHESIZER = 0xce9f7c76_97f4_4ced_ad68_d51c458e45c6;
    IID_ISPEECHSYNTHESIZER2 = 0xa7c5ecb2_4339_4d6a_bbf8_c7a4f1544c2e;
    IID_ISPEECHSYNTHESIZEROPTIONS = 0xa0e23871_cc3d_43c9_91b1_ee185324d83d;
    IID_ISPEECHSYNTHESIZEROPTIONS2 = 0x1cbef60e_119c_4bed_b118_d250c3a25793;
    IID_ISPEECHSYNTHESIZEROPTIONS3 = 0x401ed877_902c_4814_a582_a5d0c0769fa8;
    IID_IVOICEINFORMATION = 0xb127d6a4_1291_4604_aa9c_83134083352c;
    IID_IINSTALLEDVOICESSTATIC = 0x7d526ecc_7533_4c3f_85be_888c2baeebdc;
    /// IVectorView<VoiceInformation>: a parameterized interface, so its id is derived from its
    /// signature ([`VECTOR_SIGNATURE`], checked by the test `vector_view_iid_is_derived_from_its_signature`).
    IID_IVECTORVIEW_VOICEINFORMATION = 0xee8d63ce_51ac_5984_891b_d232fa7f6453;
}

/// The generic IVectorView's own id (Windows.Foundation.Collections), as the signature names it.
pub const IID_IVECTORVIEW_GENERIC: &str = "bbe1fa4c-b0e3-4583-baef-1f1b2e483e56";
pub const VECTOR_SIGNATURE: &str = "pinterface({bbe1fa4c-b0e3-4583-baef-1f1b2e483e56};rc(Windows.Media.SpeechSynthesis.VoiceInformation;{b127d6a4-1291-4604-aa9c-83134083352c}))";

pub const CLASS: &str = "Windows.Media.SpeechSynthesis.SpeechSynthesizer";
pub const OPTIONS_CLASS: &str = "Windows.Media.SpeechSynthesis.SpeechSynthesizerOptions";
pub const VOICE_CLASS: &str = "Windows.Media.SpeechSynthesis.VoiceInformation";
pub const VECTOR_CLASS: &str =
    "Windows.Foundation.Collections.IVectorView`1<Windows.Media.SpeechSynthesis.VoiceInformation>";

/// VoiceGender (Male 0, Female 1).
pub const VOICE_GENDER_FEMALE: i32 = 1;

/// The one voice's fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Voice {
    pub display_name: String,
    pub id: String,
    pub language: String,
    pub description: String,
    pub gender: i32,
}

pub const VOICE_ID: &str = "VMMATE_TTS_DEFAULT";
pub const VOICE_NAME: &str = "VMMate Voice";
pub const FALLBACK_LANGUAGE: &str = "en-US";

/// The BCP-47 tag of the user's locale name (`GetUserDefaultLocaleName`: `de-DE`, or
/// `de-DE_phoneb` with a sort order, which is dropped), `en-US` when there is none or it is not a
/// plain tag.
pub fn language(locale: Option<&str>) -> String {
    let tag = locale
        .map(|l| l.split('_').next().unwrap_or(""))
        .unwrap_or("");
    let plain = (2..=84).contains(&tag.len())
        && tag.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !tag.ends_with('-')
        && !tag.contains("--");
    if plain {
        tag.to_string()
    } else {
        FALLBACK_LANGUAGE.to_string()
    }
}

pub fn voice(locale: Option<&str>) -> Voice {
    let language = language(locale);
    Voice {
        display_name: VOICE_NAME.to_string(),
        id: VOICE_ID.to_string(),
        description: format!("{VOICE_NAME} - {language}"),
        language,
        gender: VOICE_GENDER_FEMALE,
    }
}

/// `put_Voice`: the only installed voice is ours, so only a voice with its id is one.
pub fn accepts_voice(id: &str) -> bool {
    id == VOICE_ID
}

/// SpeechAppendedSilence / SpeechPunctuationSilence: Default 0, Min 1.
pub const SILENCE_MAX: i32 = 1;

/// One synthesizer's options, with Windows' defaults and documented ranges.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Options {
    pub word_boundaries: bool,
    pub sentence_boundaries: bool,
    pub volume: f64,
    pub rate: f64,
    pub pitch: f64,
    pub appended_silence: i32,
    pub punctuation_silence: i32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            word_boundaries: false,
            sentence_boundaries: false,
            volume: 1.0,
            rate: 1.0,
            pitch: 1.0,
            appended_silence: 0,
            punctuation_silence: 0,
        }
    }
}

fn in_range(v: f64, lo: f64, hi: f64) -> Result<f64, Hresult> {
    if (lo..=hi).contains(&v) {
        Ok(v)
    } else {
        Err(E_INVALIDARG)
    }
}

impl Options {
    /// AudioVolume: 0.0 to 1.0.
    pub fn set_volume(&mut self, v: f64) -> Result<(), Hresult> {
        self.volume = in_range(v, 0.0, 1.0)?;
        Ok(())
    }

    /// SpeakingRate: 0.5 to 6.0.
    pub fn set_rate(&mut self, v: f64) -> Result<(), Hresult> {
        self.rate = in_range(v, 0.5, 6.0)?;
        Ok(())
    }

    /// AudioPitch: 0.0 to 2.0.
    pub fn set_pitch(&mut self, v: f64) -> Result<(), Hresult> {
        self.pitch = in_range(v, 0.0, 2.0)?;
        Ok(())
    }

    pub fn set_appended_silence(&mut self, v: i32) -> Result<(), Hresult> {
        if !(0..=SILENCE_MAX).contains(&v) {
            return Err(E_INVALIDARG);
        }
        self.appended_silence = v;
        Ok(())
    }

    pub fn set_punctuation_silence(&mut self, v: i32) -> Result<(), Hresult> {
        if !(0..=SILENCE_MAX).contains(&v) {
            return Err(E_INVALIDARG);
        }
        self.punctuation_silence = v;
        Ok(())
    }
}

/// IVectorView::GetAt: an index past the end is E_BOUNDS.
pub fn check_index(index: u32, size: u32) -> Result<(), Hresult> {
    if index < size { Ok(()) } else { Err(E_BOUNDS) }
}

/// IVectorView::GetMany: how many items go out (`start == size` gives none; past it E_BOUNDS).
pub fn many(start: u32, capacity: u32, size: u32) -> Result<u32, Hresult> {
    if start > size {
        return Err(E_BOUNDS);
    }
    Ok(capacity.min(size - start))
}

/// Wine's windows.media.speech.dll, which synthesis is forwarded to: the `DllPath` the controller
/// saved (`VmmateWineDllPath`, crates/vmmate/src/winclasses.rs), else the DLL's name (searched in
/// system32 only). Never this DLL itself, whatever the saved value says.
pub fn wine_dll_path(saved: Option<&str>) -> &str {
    const WINE_DLL: &str = "windows.media.speech.dll";
    let Some(s) = saved.map(str::trim).filter(|s| !s.is_empty()) else {
        return WINE_DLL;
    };
    let file = s.rsplit(['\\', '/']).next().unwrap_or(s);
    if file.eq_ignore_ascii_case("vmmate_speech.dll") {
        WINE_DLL
    } else {
        s
    }
}

#[cfg(windows)]
mod win;

#[cfg(test)]
mod tests;
