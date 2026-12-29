//! Under Wine (x86_64, i686; scripts/wine-tests.py): what Qt 6's winrt text-to-speech engine
//! does, in its order, then each object's QI ladder, bounds and counts.

use super::*;
use crate::{E_BOUNDS, FALLBACK_LANGUAGE, VOICE_ID, VOICE_NAME};

fn h(s: &str) -> Hstring {
    let mut out = null_mut();
    // SAFETY: out is writable.
    assert_eq!(unsafe { hstring(s, &mut out) }, S_OK);
    out
}

fn take(x: Hstring) -> String {
    // SAFETY: an HSTRING a getter just returned.
    let s = unsafe { text(x) }.unwrap();
    if !x.is_null() {
        // SAFETY: the test's reference.
        unsafe { (strings().unwrap().delete)(x) };
    }
    s
}

/// The vtable of an interface pointer, as type `V`.
fn vt<V>(p: This) -> &'static V {
    // SAFETY: the tests name the vtable type of the interface they hold.
    unsafe { &**(p as *mut *const V) }
}

fn insp_vt(p: This) -> &'static InspVtbl {
    vt::<InspVtbl>(p)
}

fn query(p: This, iid: &Guid) -> This {
    let mut out = null_mut();
    assert_eq!(
        // SAFETY: a live interface; valid arguments.
        unsafe { (insp_vt(p).qi)(p, iid, &mut out) },
        S_OK,
        "{iid:?}"
    );
    out
}

fn release(p: This) -> u32 {
    // SAFETY: the test's reference.
    unsafe { (insp_vt(p).release)(p) }
}

fn factory() -> This {
    let class = h(CLASS);
    let mut f = null_mut();
    // SAFETY: a live HSTRING and a writable out pointer.
    assert_eq!(unsafe { DllGetActivationFactory(class, &mut f) }, S_OK);
    take(class);
    f
}

/// A synthesizer of Wine's own windows.media.speech.dll, straight from its factory (null when
/// the DLL or the class is missing).
fn wine_synth_direct() -> This {
    let name: Vec<u16> = "windows.media.speech.dll\0".encode_utf16().collect();
    // SAFETY: a NUL-terminated name.
    let m = unsafe { LoadLibraryW(name.as_ptr()) };
    if m.is_null() {
        return null_mut();
    }
    // SAFETY: a loaded module and a NUL-terminated name.
    let p = unsafe { GetProcAddress(m, c"DllGetActivationFactory".as_ptr().cast()) };
    if p.is_null() {
        return null_mut();
    }
    // SAFETY: the export's documented signature.
    let get = unsafe {
        std::mem::transmute::<*mut c_void, unsafe extern "system" fn(Hstring, *mut This) -> Hresult>(
            p,
        )
    };
    let class = h(CLASS);
    let mut f = null_mut();
    // SAFETY: a live HSTRING and a writable out pointer.
    let hr = unsafe { get(class, &mut f) };
    take(class);
    if hr < 0 {
        return null_mut();
    }
    let mut i = null_mut();
    assert_eq!(
        // SAFETY: Wine's IActivationFactory.
        unsafe { (vt::<ActivationVtbl>(f).activate_instance)(f, &mut i) },
        S_OK
    );
    let s = query(i, &IID_ISPEECHSYNTHESIZER);
    release(i);
    release(f);
    s
}

fn string(p: This, get: unsafe extern "system" fn(This, *mut Hstring) -> Hresult) -> String {
    let mut s = null_mut();
    // SAFETY: a live object's getter; s is writable.
    assert_eq!(unsafe { get(p, &mut s) }, S_OK);
    take(s)
}

#[test]
fn qt6_winrt_engine_sequence() {
    // RoActivateInstance: factory, ActivateInstance, QI ISpeechSynthesizer
    let f = factory();
    let mut insp = null_mut();
    assert_eq!(
        // SAFETY: the factory's slot 0 is IActivationFactory.
        unsafe { (vt::<ActivationVtbl>(f).activate_instance)(f, &mut insp) },
        S_OK
    );
    let synth = query(insp, &IID_ISPEECHSYNTHESIZER);
    release(insp);
    // voice(): get_Voice, read unchecked
    let mut v = null_mut();
    assert_eq!(
        // SAFETY: a live ISpeechSynthesizer.
        unsafe { (vt::<Synth1Vtbl>(synth).voice)(synth, &mut v) },
        S_OK
    );
    assert!(!v.is_null());
    let vv = vt::<VoiceVtbl>(v);
    assert_eq!(string(v, vv.display_name), VOICE_NAME);
    assert_eq!(string(v, vv.id), VOICE_ID);
    let lang = string(v, vv.language);
    assert!(!lang.is_empty() && lang.contains('-'), "{lang}");
    assert_eq!(string(v, vv.description), format!("{VOICE_NAME} - {lang}"));
    let mut g = -1;
    // SAFETY: a live voice.
    assert_eq!(unsafe { (vv.gender)(v, &mut g) }, S_OK);
    assert_eq!(g, crate::VOICE_GENDER_FEMALE);
    // the constructor: QI ISpeechSynthesizer2, get_Options, put_IncludeSentenceBoundaryMetadata
    let s2 = query(synth, &IID_ISPEECHSYNTHESIZER2);
    let mut o = null_mut();
    // SAFETY: a live ISpeechSynthesizer2.
    assert_eq!(unsafe { (vt::<Synth2Vtbl>(s2).options)(s2, &mut o) }, S_OK);
    assert!(!o.is_null());
    let ov = vt::<Options1Vtbl>(o);
    let mut b = 9u8;
    // SAFETY: a live ISpeechSynthesizerOptions.
    unsafe {
        assert_eq!((ov.set_sentence)(o, 1), S_OK);
        assert_eq!((ov.sentence)(o, &mut b), S_OK);
        assert_eq!(b, 1);
        assert_eq!((ov.word)(o, &mut b), S_OK);
        assert_eq!(b, 0);
    }
    // QI ISpeechSynthesizerOptions2: pitch, volume, rate as Qt maps them
    let o2 = query(o, &IID_ISPEECHSYNTHESIZEROPTIONS2);
    let o2v = vt::<Options2Vtbl>(o2);
    let mut x = 0.0;
    // SAFETY: a live ISpeechSynthesizerOptions2.
    unsafe {
        assert_eq!((o2v.set_pitch)(o2, 1.5), S_OK);
        assert_eq!((o2v.set_volume)(o2, 0.7), S_OK);
        assert_eq!((o2v.set_rate)(o2, 3.5), S_OK);
        assert_eq!((o2v.pitch)(o2, &mut x), S_OK);
        assert_eq!(x, 1.5);
        assert_eq!((o2v.volume)(o2, &mut x), S_OK);
        assert_eq!(x, 0.7);
        assert_eq!((o2v.rate)(o2, &mut x), S_OK);
        assert_eq!(x, 3.5);
        assert_eq!((o2v.set_pitch)(o2, 2.5), E_INVALIDARG);
        assert_eq!((o2v.set_rate)(o2, 0.1), E_INVALIDARG);
        assert_eq!((o2v.pitch)(o2, &mut x), S_OK);
        assert_eq!(x, 1.5, "a refused value changes nothing");
    }
    // the same options object through a second get_Options
    let mut o_again = null_mut();
    assert_eq!(
        // SAFETY: as above.
        unsafe { (vt::<Synth2Vtbl>(s2).options)(s2, &mut o_again) },
        S_OK
    );
    assert_eq!(o_again, o, "one options object per synthesizer");
    // availableVoices(): IInstalledVoicesStatic::get_AllVoices, get_Size, GetAt
    let ivs = query(f, &IID_IINSTALLEDVOICESSTATIC);
    let mut list = null_mut();
    assert_eq!(
        // SAFETY: a live IInstalledVoicesStatic.
        unsafe { (vt::<VoicesVtbl>(ivs).all_voices)(ivs, &mut list) },
        S_OK
    );
    let lv = vt::<VectorVtbl>(list);
    let (mut n, mut first) = (0u32, null_mut());
    // SAFETY: a live IVectorView<VoiceInformation>.
    unsafe {
        assert_eq!((lv.size)(list, &mut n), S_OK);
        assert_eq!(n, 1);
        assert_eq!((lv.get_at)(list, 0, &mut first), S_OK);
    }
    assert_eq!(string(first, vt::<VoiceVtbl>(first).id), VOICE_ID);
    // setVoice(): put_Voice with a listed voice
    assert_eq!(
        // SAFETY: a live ISpeechSynthesizer and voice.
        unsafe { (vt::<Synth1Vtbl>(synth).set_voice)(synth, first) },
        S_OK
    );
    // speak(): what Wine's own synthesizer answers (synthesis_is_wines checks it is the same)
    let text = h("hello");
    let mut op = std::ptr::dangling_mut::<c_void>();
    // SAFETY: as above.
    let hr = unsafe { (vt::<Synth1Vtbl>(synth).text_to_stream)(synth, text, &mut op) };
    assert_eq!(hr >= 0, !op.is_null(), "{hr:#x}");
    if !op.is_null() {
        release(op);
    }
    take(text);
    for p in [first, list, ivs, o_again, o2, o, s2, v] {
        release(p);
    }
    assert_eq!(release(synth), 0, "the synthesizer's last reference");
    release(f);
}

#[test]
fn factory_serves_only_the_synthesizer() {
    for other in [
        "Windows.Media.SpeechRecognition.SpeechRecognizer",
        "",
        "windows.media.speechsynthesis.speechsynthesizer",
    ] {
        let c = h(other);
        let mut f = std::ptr::dangling_mut::<c_void>();
        assert_eq!(
            // SAFETY: a live (or null) HSTRING and a writable out pointer.
            unsafe { DllGetActivationFactory(c, &mut f) },
            CLASS_E_CLASSNOTAVAILABLE,
            "{other:?}"
        );
        assert!(f.is_null());
        take(c);
    }
    let c = h(CLASS);
    // SAFETY: a null out pointer is refused before use.
    assert_eq!(unsafe { DllGetActivationFactory(c, null_mut()) }, E_POINTER);
    take(c);
    // SAFETY: no arguments.
    assert_eq!(unsafe { DllCanUnloadNow() }, S_FALSE);
    let f = factory();
    assert_eq!(query(f, &IID_IUNKNOWN), f, "one identity");
    assert_eq!(query(f, &IID_IAGILEOBJECT), f);
    assert_eq!(
        query(query(f, &IID_IINSTALLEDVOICESSTATIC), &IID_IINSPECTABLE),
        f
    );
    let mut x = std::ptr::dangling_mut::<c_void>();
    assert_eq!(
        // SAFETY: a live factory.
        unsafe { (insp_vt(f).qi)(f, &IID_ISPEECHSYNTHESIZER, &mut x) },
        E_NOINTERFACE
    );
    assert!(x.is_null());
    let (mut n, mut ids) = (0u32, null_mut());
    // SAFETY: a live factory; out pointers writable.
    unsafe {
        assert_eq!((insp_vt(f).get_iids)(f, &mut n, &mut ids), S_OK);
        assert_eq!(
            std::slice::from_raw_parts(ids, n as usize),
            [IID_IACTIVATIONFACTORY, IID_IINSTALLEDVOICESSTATIC]
        );
    }
    assert_eq!(string(f, insp_vt(f).get_runtime_class_name), CLASS);
}

#[test]
fn synthesizer_interfaces_names_and_close() {
    let f = factory();
    let mut s = null_mut();
    assert_eq!(
        // SAFETY: the factory's slot 0.
        unsafe { (vt::<ActivationVtbl>(f).activate_instance)(f, &mut s) },
        S_OK
    );
    let (mut n, mut ids) = (0u32, null_mut());
    // SAFETY: a live synthesizer.
    unsafe {
        assert_eq!((insp_vt(s).get_iids)(s, &mut n, &mut ids), S_OK);
        assert_eq!(
            std::slice::from_raw_parts(ids, n as usize),
            [
                IID_ISPEECHSYNTHESIZER,
                IID_ISPEECHSYNTHESIZER2,
                IID_ICLOSABLE
            ]
        );
    }
    assert_eq!(string(s, insp_vt(s).get_runtime_class_name), CLASS);
    let mut trust = -1;
    // SAFETY: as above.
    assert_eq!(unsafe { (insp_vt(s).get_trust_level)(s, &mut trust) }, S_OK);
    assert_eq!(trust, 0, "BaseTrust");
    let s2 = query(s, &IID_ISPEECHSYNTHESIZER2);
    let c = query(s2, &IID_ICLOSABLE);
    assert_eq!(query(c, &IID_IUNKNOWN), s, "one identity from every slot");
    // put_Voice: a null voice is refused
    assert_eq!(
        // SAFETY: a live synthesizer; a null voice is refused before use.
        unsafe { (vt::<Synth1Vtbl>(s).set_voice)(s, null_mut()) },
        E_INVALIDARG
    );
    // Close: idempotent, then the synthesizer is closed
    // SAFETY: live interfaces; out pointers writable.
    unsafe {
        assert_eq!((vt::<ClosableVtbl>(c).close)(c), S_OK);
        assert_eq!((vt::<ClosableVtbl>(c).close)(c), S_OK);
        let mut v = std::ptr::dangling_mut::<c_void>();
        assert_eq!((vt::<Synth1Vtbl>(s).voice)(s, &mut v), RO_E_CLOSED);
        assert!(v.is_null());
        assert_eq!((vt::<Synth2Vtbl>(s2).options)(s2, &mut v), RO_E_CLOSED);
    }
    // counts: create 1 + QI s2 + QI c + QI IUnknown = 4
    release(s);
    release(s2);
    release(c);
    assert_eq!(release(s), 0);
    release(f);
}

#[test]
fn options_interfaces_and_defaults() {
    let f = factory();
    let mut s = null_mut();
    assert_eq!(
        // SAFETY: the factory's slot 0.
        unsafe { (vt::<ActivationVtbl>(f).activate_instance)(f, &mut s) },
        S_OK
    );
    let s2 = query(s, &IID_ISPEECHSYNTHESIZER2);
    let mut o = null_mut();
    // SAFETY: a live ISpeechSynthesizer2.
    assert_eq!(unsafe { (vt::<Synth2Vtbl>(s2).options)(s2, &mut o) }, S_OK);
    release(s2);
    assert_eq!(release(s), 0, "the options outlive their synthesizer");
    assert_eq!(
        string(o, insp_vt(o).get_runtime_class_name),
        crate::OPTIONS_CLASS
    );
    let o2 = query(o, &IID_ISPEECHSYNTHESIZEROPTIONS2);
    let o3 = query(o2, &IID_ISPEECHSYNTHESIZEROPTIONS3);
    assert_eq!(query(o3, &IID_ISPEECHSYNTHESIZEROPTIONS), o);
    let (mut x, mut e) = (0.0, -1);
    // SAFETY: live options interfaces.
    unsafe {
        let v2 = vt::<Options2Vtbl>(o2);
        for get in [v2.volume, v2.rate, v2.pitch] {
            assert_eq!(get(o2, &mut x), S_OK);
            assert_eq!(x, 1.0, "Windows' defaults");
        }
        assert_eq!((v2.volume)(o2, null_mut()), E_POINTER);
        let v3 = vt::<Options3Vtbl>(o3);
        assert_eq!((v3.appended)(o3, &mut e), S_OK);
        assert_eq!(e, 0);
        assert_eq!((v3.set_appended)(o3, 1), S_OK);
        assert_eq!((v3.set_punctuation)(o3, 1), S_OK);
        assert_eq!((v3.set_punctuation)(o3, 2), E_INVALIDARG);
        assert_eq!((v3.punctuation)(o3, &mut e), S_OK);
        assert_eq!(e, 1);
        assert_eq!((v3.appended)(o3, &mut e), S_OK);
        assert_eq!(e, 1);
    }
    release(o3);
    release(o2);
    release(o);
    assert_eq!(release(o), 0, "two references: get_Options and the last QI");
    release(f);
}

#[test]
fn voice_list_bounds_and_identity() {
    let f = factory();
    let ivs = query(f, &IID_IINSTALLEDVOICESSTATIC);
    let (mut list, mut dv) = (null_mut(), null_mut());
    // SAFETY: a live IInstalledVoicesStatic.
    unsafe {
        assert_eq!((vt::<VoicesVtbl>(ivs).all_voices)(ivs, &mut list), S_OK);
        assert_eq!((vt::<VoicesVtbl>(ivs).default_voice)(ivs, &mut dv), S_OK);
    }
    let lv = vt::<VectorVtbl>(list);
    let (mut v, mut i, mut found) = (std::ptr::dangling_mut::<c_void>(), 7u32, 7u8);
    let mut items = [null_mut::<c_void>(); 3];
    let mut got = 9u32;
    // SAFETY: a live IVectorView<VoiceInformation>; out pointers writable.
    unsafe {
        assert_eq!((lv.get_at)(list, 1, &mut v), E_BOUNDS);
        assert!(v.is_null());
        assert_eq!((lv.index_of)(list, dv, &mut i, &mut found), S_OK);
        assert_eq!((i, found), (0, 1));
        assert_eq!((lv.index_of)(list, ivs, &mut i, &mut found), S_OK);
        assert_eq!(found, 0);
        assert_eq!(
            (lv.get_many)(list, 0, 3, items.as_mut_ptr(), &mut got),
            S_OK
        );
        assert_eq!(got, 1);
        assert_eq!(items[0], dv, "the default voice is the listed one");
        assert!(items[1].is_null());
        assert_eq!(
            (lv.get_many)(list, 1, 3, items.as_mut_ptr(), &mut got),
            S_OK
        );
        assert_eq!(got, 0);
        assert_eq!(
            (lv.get_many)(list, 2, 3, items.as_mut_ptr(), &mut got),
            E_BOUNDS
        );
        assert_eq!((lv.get_many)(list, 0, 0, null_mut(), &mut got), S_OK);
        assert_eq!(got, 0);
    }
    assert_eq!(query(list, &IID_IVECTORVIEW_VOICEINFORMATION), list);
    assert_eq!(
        string(list, insp_vt(list).get_runtime_class_name),
        VECTOR_CLASS
    );
    assert_eq!(
        string(dv, insp_vt(dv).get_runtime_class_name),
        crate::VOICE_CLASS
    );
    let lang = string(dv, vt::<VoiceVtbl>(dv).language);
    assert!(lang == FALLBACK_LANGUAGE || lang.len() >= 2, "{lang}");
    release(f);
}

/// Both Synthesize calls answer as Wine's own synthesizer does, so an app that speaks never does
/// worse with ours; after Close, RO_E_CLOSED.
#[test]
fn synthesis_is_wines() {
    let f = factory();
    let mut s = null_mut();
    assert_eq!(
        // SAFETY: the factory's slot 0.
        unsafe { (vt::<ActivationVtbl>(f).activate_instance)(f, &mut s) },
        S_OK
    );
    let w = wine_synth_direct();
    let text = h("<speak version='1.0' xml:lang='en-US'>hello</speak>");
    let call = |p: This, ssml: bool| {
        let mut op = std::ptr::dangling_mut::<c_void>();
        let v = vt::<Synth1Vtbl>(p);
        let m = if ssml {
            v.ssml_to_stream
        } else {
            v.text_to_stream
        };
        // SAFETY: a live ISpeechSynthesizer, a live HSTRING and a writable out pointer.
        let hr = unsafe { m(p, text, &mut op) };
        assert_eq!(hr >= 0, !op.is_null(), "{hr:#x}");
        if !op.is_null() {
            release(op);
        }
        hr
    };
    for ssml in [false, true] {
        let ours = call(s, ssml);
        if w.is_null() {
            assert_eq!(ours, E_NOTIMPL, "no Wine synthesizer to forward to");
        } else {
            assert_eq!(ours, call(w, ssml), "ssml {ssml}");
        }
    }
    let c = query(s, &IID_ICLOSABLE);
    // SAFETY: live interfaces; out pointers writable.
    unsafe {
        assert_eq!((vt::<ClosableVtbl>(c).close)(c), S_OK);
        let mut op = std::ptr::dangling_mut::<c_void>();
        assert_eq!(
            (vt::<Synth1Vtbl>(s).text_to_stream)(s, text, &mut op),
            RO_E_CLOSED
        );
        assert!(op.is_null());
    }
    take(text);
    release(c);
    assert_eq!(release(s), 0, "Wine's synthesizer goes with ours");
    if !w.is_null() {
        release(w);
    }
    release(f);
}
