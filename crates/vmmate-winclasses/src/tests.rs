use super::*;

const WINE: &str = "WINE REGISTRY Version 2\n;; All keys relative to \\\\Machine\n\n#arch=win64\n\n[Software\\\\Microsoft\\\\WindowsRuntime\\\\ActivatableClassId\\\\Windows.Media.SpeechSynthesis.SpeechSynthesizer] 1731400000\n#time=1db34a0c1d2e3f4\n\"DllPath\"=\"C:\\\\windows\\\\system32\\\\windows.media.speech.dll\"\n\n[Software\\\\Wine] 1731400000\n#time=1db34a0c1d2e3f4\n\"Version\"=\"win10\"\n\n[Software\\\\Wow6432Node\\\\Microsoft\\\\WindowsRuntime\\\\ActivatableClassId\\\\Windows.Media.SpeechSynthesis.SpeechSynthesizer] 1731400000\n#time=1db34a0c1d2e3f4\n\"DllPath\"=\"C:\\\\windows\\\\system32\\\\windows.media.speech.dll\"\n";

const BARE: &str = "WINE REGISTRY Version 2\n;; All keys relative to \\\\Machine\n\n#arch=win64\n\n[Software\\\\Wine] 1731400000\n\"Version\"=\"win10\"\n";

fn on(t: &str, c: Class, v: View) -> (String, State) {
    apply(t, c, v, true, 1)
}

fn off(t: &str, c: Class, v: View) -> (String, State) {
    apply(t, c, v, false, 1)
}

/// The text of the key a class uses in a view (its key line up to the next key line).
fn key_text(t: &str, c: Class, v: View) -> Option<String> {
    let head = format!("[{}]", key_path(c, v).replace('\\', "\\\\"));
    let lines: Vec<&str> = t.split_inclusive('\n').collect();
    let i = lines.iter().position(|l| l.starts_with(&head))?;
    let n = lines[i + 1..]
        .iter()
        .position(|l| l.starts_with('['))
        .map_or(lines.len(), |n| i + 1 + n);
    Some(lines[i..n].concat())
}

#[test]
fn wrc_t1_inputpane_on_and_off() {
    for v in [View::Bits64, View::Bits32] {
        // no key: on writes exactly two values, off gives the text back
        assert_eq!(state(BARE, Class::InputPane, v), State::Wine);
        let (t, s) = on(BARE, Class::InputPane, v);
        assert_eq!(s, State::Ours);
        let k = key_text(&t, Class::InputPane, v).unwrap();
        assert_eq!(
            k,
            format!(
                "[{}] 1\n@=\"C:\\\\windows\\\\system32\\\\vmmate_inputpane.dll\"\n\"ThreadingModel\"=\"Both\"\n",
                key_path(Class::InputPane, v).replace('\\', "\\\\")
            )
        );
        assert_eq!(state(&t, Class::InputPane, v), State::Ours);
        // our key: on again changes nothing
        assert_eq!(on(&t, Class::InputPane, v), (t.clone(), State::Ours));
        assert_eq!(
            off(&t, Class::InputPane, v),
            (BARE.to_string(), State::Wine)
        );
        // an empty key is filled
        let head = format!(
            "[{}] 5\n",
            key_path(Class::InputPane, v).replace('\\', "\\\\")
        );
        let empty = format!("{BARE}\n{head}");
        let (t, s) = on(&empty, Class::InputPane, v);
        assert_eq!(s, State::Ours);
        assert!(t.starts_with(&empty), "{t}");
        // a foreign value, a third value, or a subkey: somebody else's, left alone
        for foreign in [
            format!("{head}@=\"C:\\\\other\\\\pane.dll\"\n"),
            format!(
                "{head}@=\"C:\\\\windows\\\\system32\\\\vmmate_inputpane.dll\"\n\"ThreadingModel\"=\"Both\"\n\"x\"=dword:00000001\n"
            ),
            format!(
                "{head}\n[{}\\\\Sub] 5\n\"a\"=\"b\"\n",
                key_path(Class::InputPane, v).replace('\\', "\\\\")
            ),
            format!("{head}\"ThreadingModel\"=\"Apartment\"\n"),
        ] {
            let text = format!("{BARE}\n{foreign}");
            assert_eq!(
                state(&text, Class::InputPane, v),
                State::Foreign,
                "{foreign}"
            );
            assert_eq!(
                on(&text, Class::InputPane, v),
                (text.clone(), State::Foreign)
            );
            assert_eq!(
                off(&text, Class::InputPane, v),
                (text.clone(), State::Foreign)
            );
        }
    }
    // off removes the {clsid} key above ours when nothing else is in or under it, and keeps it
    // otherwise
    let clsid = format!("[Software\\\\Classes\\\\CLSID\\\\{INPUTPANE_CLSID}] 5\n");
    let text = format!("{BARE}\n{clsid}");
    let (t, _) = on(&text, Class::InputPane, View::Bits64);
    assert_eq!(off(&t, Class::InputPane, View::Bits64).0, BARE);
    let text = format!("{BARE}\n{clsid}@=\"Input pane\"\n");
    let (t, _) = on(&text, Class::InputPane, View::Bits64);
    assert_eq!(off(&t, Class::InputPane, View::Bits64).0, text);
}

#[test]
fn wrc_t2_speech_on_and_off() {
    for v in [View::Bits64, View::Bits32] {
        // from Wine's registration: DllPath ours, Wine's line kept as VmmateWineDllPath
        assert_eq!(state(WINE, Class::Speech, v), State::Wine);
        let (t, s) = on(WINE, Class::Speech, v);
        assert_eq!(s, State::Ours);
        let k = key_text(&t, Class::Speech, v).unwrap();
        assert!(k.contains("\"DllPath\"=\"C:\\\\windows\\\\system32\\\\vmmate_speech.dll\"\n\"VmmateWineDllPath\"=\"C:\\\\windows\\\\system32\\\\windows.media.speech.dll\"\n"), "{k}");
        assert_eq!(on(&t, Class::Speech, v), (t.clone(), State::Ours));
        assert_eq!(off(&t, Class::Speech, v), (WINE.to_string(), State::Wine));
        // from no registration: a key with DllPath only; off removes it
        let (t, s) = on(BARE, Class::Speech, v);
        assert_eq!(s, State::Ours);
        assert!(!t.contains(KEPT));
        assert_eq!(off(&t, Class::Speech, v), (BARE.to_string(), State::Wine));
        // a key without DllPath (other values only): DllPath added, nothing kept
        let head = format!("[{}] 5\n", key_path(Class::Speech, v).replace('\\', "\\\\"));
        let other = format!("{BARE}\n{head}\"ActivationType\"=dword:00000001\n");
        let (t, _) = on(&other, Class::Speech, v);
        assert!(
            t.contains("\"ActivationType\"=dword:00000001\n\"DllPath\"=") && !t.contains(KEPT),
            "{t}"
        );
        assert_eq!(off(&t, Class::Speech, v).0, other);
        // a foreign DllPath, or one that is not a string: left alone
        for d in [
            "\"D:\\\\tts\\\\speech.dll\"",
            "hex(2):43,00,00,00",
            "\"C:\\\\windows\\\\system32\\\\windows.media.speech.dll.bak\"",
        ] {
            let text = format!("{BARE}\n{head}\"DllPath\"={d}\n");
            assert_eq!(state(&text, Class::Speech, v), State::Foreign, "{d}");
            assert_eq!(on(&text, Class::Speech, v), (text.clone(), State::Foreign));
            assert_eq!(off(&text, Class::Speech, v), (text.clone(), State::Foreign));
        }
        // Wine's DLL in any case and any folder is Wine's
        let text =
            format!("{BARE}\n{head}\"dllpath\"=\"Z:\\\\Wine\\\\WINDOWS.MEDIA.SPEECH.DLL\"\n");
        assert_eq!(state(&text, Class::Speech, v), State::Wine);
        let (t, _) = on(&text, Class::Speech, v);
        assert!(
            t.contains("\"VmmateWineDllPath\"=\"Z:\\\\Wine\\\\WINDOWS.MEDIA.SPEECH.DLL\""),
            "{t}"
        );
    }
}

#[test]
fn wrc_t3_off_after_somebody_else_replaced_ours() {
    let (t, _) = on(WINE, Class::Speech, View::Bits64);
    let theirs = t.replacen("vmmate_speech.dll", "their_speech.dll", 1);
    let (t, s) = off(&theirs, Class::Speech, View::Bits64);
    assert_eq!(s, State::Foreign);
    assert_eq!(
        t,
        theirs.replacen(
            "\"VmmateWineDllPath\"=\"C:\\\\windows\\\\system32\\\\windows.media.speech.dll\"\n",
            "",
            1
        )
    );
    assert!(t.contains("their_speech.dll") && !t.contains(KEPT));
}

#[test]
fn wrc_t4_views_are_independent() {
    for c in [Class::Speech, Class::InputPane] {
        let (t, _) = on(WINE, c, View::Bits64);
        assert_eq!(state(&t, c, View::Bits64), State::Ours);
        assert_eq!(state(&t, c, View::Bits32), State::Wine);
        assert_eq!(
            key_text(&t, c, View::Bits32),
            key_text(WINE, c, View::Bits32)
        );
        let (t2, _) = on(&t, c, View::Bits32);
        let (t3, _) = off(&t2, c, View::Bits64);
        assert_eq!(state(&t3, c, View::Bits64), State::Wine);
        assert_eq!(state(&t3, c, View::Bits32), State::Ours);
        assert_eq!(off(&t3, c, View::Bits32).0, WINE);
    }
}

#[test]
fn wrc_t5_on_then_off_gives_back_the_text() {
    for base in [WINE, BARE] {
        for c in [Class::Speech, Class::InputPane] {
            for v in [View::Bits64, View::Bits32] {
                let (t, _) = on(base, c, v);
                assert_ne!(t, base);
                assert_eq!(off(&t, c, v).0, base, "{c:?} {v:?}");
            }
        }
    }
    // off without ours changes nothing
    for c in [Class::Speech, Class::InputPane] {
        assert_eq!(off(WINE, c, View::Bits64), (WINE.to_string(), State::Wine));
    }
}

#[test]
fn wrc11_report() {
    assert_eq!(report(true, State::Ours, State::Wine), (true, None));
    assert_eq!(
        report(true, State::Foreign, State::Ours).1,
        Some("the class is registered by somebody else")
    );
    assert_eq!(
        report(true, State::Wine, State::Ours).1,
        Some("only the 32-bit file is in place")
    );
    assert_eq!(report(false, State::Wine, State::Wine), (false, None));
}

/// The key line of a class's key in a view, with a stamp.
fn head(c: Class, v: View, stamp: u32) -> String {
    format!("[{}] {stamp}\n", key_path(c, v).replace('\\', "\\\\"))
}

#[test]
fn l1_a_foreign_value_in_any_section_counts() {
    for v in [View::Bits64, View::Bits32] {
        // the input pane: a foreign default value, then an empty section of the same key
        let c = Class::InputPane;
        let t = format!(
            "{BARE}\n{}@=\"C:\\\\other\\\\pane.dll\"\n\n{}",
            head(c, v, 5),
            head(c, v, 6)
        );
        assert_eq!(state(&t, c, v), State::Foreign);
        assert_eq!(on(&t, c, v), (t.clone(), State::Foreign));
        assert_eq!(off(&t, c, v), (t.clone(), State::Foreign));
        // ours split over two sections is still ours, and off removes both
        let ours = format!(
            "{BARE}\n{}@=\"C:\\\\windows\\\\system32\\\\vmmate_inputpane.dll\"\n\n{}\"ThreadingModel\"=\"Both\"\n",
            head(c, v, 5),
            head(c, v, 6)
        );
        assert_eq!(state(&ours, c, v), State::Ours);
        assert_eq!(off(&ours, c, v), (BARE.to_string(), State::Wine));

        // speech: a foreign DllPath, then an empty section of the same key
        let c = Class::Speech;
        let t = format!(
            "{BARE}\n{}\"DllPath\"=\"C:\\\\other\\\\speech.dll\"\n\n{}",
            head(c, v, 5),
            head(c, v, 6)
        );
        assert_eq!(state(&t, c, v), State::Foreign);
        assert_eq!(on(&t, c, v), (t.clone(), State::Foreign));
        // Wine's DllPath in an earlier section: on keeps it and gives it back
        let wine = format!(
            "{BARE}\n{}\"DllPath\"=\"C:\\\\windows\\\\system32\\\\windows.media.speech.dll\"\n\n{}\"ActivationType\"=dword:00000001\n",
            head(c, v, 5),
            head(c, v, 6)
        );
        let (t, s) = on(&wine, c, v);
        assert_eq!(s, State::Ours);
        assert!(t.contains("vmmate_speech.dll") && t.contains(KEPT), "{t}");
        assert_eq!(off(&t, c, v), (wine.clone(), State::Wine));
    }
}

#[test]
fn l2_line_ends_and_a_missing_final_newline_come_back_exactly() {
    let crlf_wine = WINE.replace('\n', "\r\n");
    let crlf_bare = BARE.replace('\n', "\r\n");
    let open_wine = WINE.trim_end_matches('\n').to_string();
    let open_bare = BARE.trim_end_matches('\n').to_string();
    for base in [&crlf_wine, &crlf_bare, &open_wine, &open_bare] {
        for c in [Class::Speech, Class::InputPane] {
            for v in [View::Bits64, View::Bits32] {
                let (t, s) = on(base, c, v);
                assert_eq!(s, State::Ours, "{c:?} {v:?}");
                assert_eq!(state(&t, c, v), State::Ours, "{t:?}");
                if base.contains("\r\n") {
                    assert!(
                        !t.replace("\r\n", "").contains('\n'),
                        "new lines keep CRLF: {t:?}"
                    );
                } else {
                    assert!(!t.ends_with('\n'), "no final newline added: {t:?}");
                }
                assert_eq!(&off(&t, c, v).0, base, "{c:?} {v:?}");
            }
        }
    }
}

#[test]
fn l5_one_parse_switches_every_view() {
    let mut doc = Doc::new(WINE);
    let mut seq = WINE.to_string();
    for c in [Class::Speech, Class::InputPane] {
        for v in [View::Bits64, View::Bits32] {
            let s = doc.apply(c, v, true, 1);
            let (t, s2) = on(&seq, c, v);
            seq = t;
            assert_eq!(s, s2);
            assert_eq!(doc.state(c, v), State::Ours);
        }
    }
    assert_eq!(doc.text(), seq);
    for c in [Class::Speech, Class::InputPane] {
        for v in [View::Bits64, View::Bits32] {
            doc.apply(c, v, false, 1);
        }
    }
    assert_eq!(doc.text(), WINE);
}

#[test]
fn wrc_t6_the_32_bit_input_pane_key_lies_under_classes_wow6432node() {
    let c = Class::InputPane;
    let v = View::Bits32;
    let (t, s) = on(BARE, c, v);
    assert_eq!(s, State::Ours);
    assert!(
        t.contains("[Software\\\\Classes\\\\Wow6432Node\\\\CLSID\\\\{D5120AA3-46BA-44C5-822D-CA8092C1FC72}\\\\InprocServer32] 1\n"),
        "{t}"
    );
    assert!(!t.contains("Software\\\\Wow6432Node\\\\Classes"), "{t}");
    assert_eq!(state(&t, c, View::Bits64), State::Wine);
    assert_eq!(off(&t, c, v), (BARE.to_string(), State::Wine));
    // a foreign key there: the 32-bit view is somebody else's, the 64-bit one is not
    let foreign = format!("{BARE}\n{}@=\"C:\\\\other\\\\pane.dll\"\n", head(c, v, 5));
    assert_eq!(on(&foreign, c, v), (foreign.clone(), State::Foreign));
    let (t, s) = on(&foreign, c, View::Bits64);
    assert_eq!(s, State::Ours);
    assert_eq!(state(&t, c, v), State::Foreign);
    // a {clsid} key at the path the engine does not keep (WRC-5a): the 32-bit view is foreign
    for unkept in [
        "[Software\\\\Wow6432Node\\\\Classes\\\\CLSID\\\\{D5120AA3-46BA-44C5-822D-CA8092C1FC72}] 5\n",
        "[Software\\\\Wow6432Node\\\\Classes\\\\CLSID\\\\{d5120aa3-46ba-44c5-822d-ca8092c1fc72}\\\\InprocServer32] 5\n@=\"C:\\\\windows\\\\system32\\\\vmmate_inputpane.dll\"\n",
    ] {
        let t = format!("{BARE}\n{unkept}");
        assert_eq!(on(&t, c, v), (t.clone(), State::Foreign), "{unkept}");
        assert_eq!(on(&t, c, View::Bits64).1, State::Ours);
    }
}

#[test]
fn wrc_t7_anything_else_in_the_clsid_key_is_foreign() {
    let c = Class::InputPane;
    for v in [View::Bits64, View::Bits32] {
        let clsid = key_path(c, v)
            .rsplit_once('\\')
            .map(|(p, _)| p.replace('\\', "\\\\"))
            .unwrap();
        for other in [
            format!("[{clsid}\\\\LocalServer32] 5\n@=\"C:\\\\other\\\\server.exe\"\n"),
            format!("[{clsid}] 5\n@=\"Other pane\"\n"),
            format!("[{clsid}\\\\TreatAs] 5\n"),
        ] {
            let t = format!("{BARE}\n{other}");
            assert_eq!(state(&t, c, v), State::Foreign, "{other}");
            assert_eq!(on(&t, c, v), (t.clone(), State::Foreign), "{other}");
            assert_eq!(off(&t, c, v), (t.clone(), State::Foreign), "{other}");
        }
        // an empty {clsid} key is nobody's: on fills it, off takes both out again
        let t = format!("{BARE}\n[{clsid}] 5\n");
        let (on_t, s) = on(&t, c, v);
        assert_eq!(s, State::Ours, "{on_t}");
        assert_eq!(off(&on_t, c, v), (BARE.to_string(), State::Wine));
    }
}
