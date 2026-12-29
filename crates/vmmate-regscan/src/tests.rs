//! The cases of docs/specs/registry-text-scan.md section 6 (T1 to T23) and the scan's own limits.
//! The policy predicates here stand in for the controller's (`tracing_var`, `native_order`); the
//! controller's own tests run the same files through the real ones.

use super::*;

/// Stand-in for the controller's `native_order` (a token of the load order starting with `n`).
fn native(order: &str) -> bool {
    order
        .split([',', ' ', '\t'])
        .any(|t| t.starts_with(['n', 'N']))
}

/// Stand-in for the controller's `tracing_var` (names in upper case).
fn tracing(name: &str, value: &str) -> bool {
    match name {
        "WINEDEBUG" => !value.is_empty() && value != "-all",
        "WINEDLLOVERRIDES" | "__CX_UNIX_WINEDLLOVERRIDES" => value
            .split(';')
            .filter_map(|e| e.split_once('='))
            .any(|(_, o)| native(o)),
        "WINEDLLPATH" | "WINESERVER" => true,
        _ => {
            name.starts_with("VMMATE_NT_TRACE")
                || name.starts_with("__CX_UNIX_")
                || name.starts_with("DYLD_")
        }
    }
}

/// The header of the specification's cases: the first line after it is line 7.
const H: &str = "WINE REGISTRY Version 2\r\n;; c\n\n#arch=win64\n[Software\\\\Wine\\\\DllOverrides] 1\n#time=1\n";

/// What vmmate recorded in the cases T18 and T19.
fn recorded(exe: &str, name: &str, data: &str) -> bool {
    exe == "game2.exe" && name == "d3d9" && data == "native"
}

struct Opts {
    user: bool,
    own_ok: bool,
    profiles: bool,
}

const USER: Opts = Opts {
    user: true,
    own_ok: true,
    profiles: true,
};

fn scan_with(text: &[u8], o: &Opts) -> Vec<String> {
    let own = |_: &str| o.own_ok;
    let choice = |e: &str, n: &str, d: &str| recorded(e, n, d);
    let policy = Policy {
        tracing_var: &tracing,
        native_order: &native,
        own_ok: &own,
        game_choice: o.profiles.then_some(&choice as GameChoice),
    };
    let mut out = Findings::new();
    let file = if o.user { "user.reg" } else { "system.reg" };
    scan(file, o.user, text, &policy, &mut out);
    out.into_vec()
}

fn s(text: &str) -> Vec<String> {
    scan_with(text.as_bytes(), &USER)
}

fn h(after: &str) -> Vec<String> {
    s(&format!("{H}{after}"))
}

#[test]
fn t01_wine_files_give_nothing() {
    assert!(
        h("\"gdi32\"=\"builtin\"\n[Other] 1\n\"bin\"=hex:00,01,\\\n  02,03,\\\n  04\n\"user32\"=\"native\"\n")
            .is_empty()
    );
}

#[test]
fn t02_spaces_around_the_equals_sign() {
    for v in [
        "\"user32\" =\"native\"",
        "\"user32\"= \"native\"",
        "\"user32\"\t=\u{b}\"n\"",
    ] {
        assert_eq!(h(&format!("{v}\n")), ["\"user32\""], "{v:?}");
    }
}

#[test]
fn t03_vt_and_ff_are_c_spaces() {
    for sp in ['\u{b}', '\u{c}'] {
        assert!(
            h(&format!("{sp}[Other] 1\n\"user32\"=\"native\"\n")).is_empty(),
            "{sp:?}"
        );
    }
}

#[test]
fn t04_t05_unicode_spaces_are_not() {
    for sp in ['\u{a0}', '\u{2003}', '\u{3000}', '\u{85}', '\u{feff}'] {
        assert_eq!(
            h(&format!("{sp}[Other] 1\n\"user32\"=\"native\"\n")),
            ["user.reg line 7 (unrecognised line)", "\"user32\""],
            "{sp:?}"
        );
        assert_eq!(
            h(&format!("{sp}\"user32\"=\"native\"\n")),
            ["user.reg line 7 (unrecognised line)"],
            "{sp:?}"
        );
    }
    for l in ["x", "!", "0a,0b", "=", "]"] {
        assert_eq!(
            h(&format!("{l}\n")),
            ["user.reg line 7 (unrecognised line)"],
            "{l}"
        );
    }
}

#[test]
fn t06_unterminated_key() {
    assert_eq!(
        h("[Unterminated\n\"user32\"=\"native\"\n"),
        ["user.reg line 7 (malformed key)"]
    );
}

#[test]
fn t07_malformed_values() {
    for l in [
        "\"user32=\"native",
        "\"user32",
        "\"user32\" \"native\"",
        "@ \"native\"",
        "\"user32\"=\"native",
    ] {
        assert_eq!(
            h(&format!("{l}\n")),
            ["user.reg line 7 (malformed value)"],
            "{l}"
        );
    }
}

#[test]
fn t08_after_a_continued_value() {
    // "bin" itself counts too: hex data under the override key is not plain (REG-31 item 7)
    assert_eq!(
        h("\"bin\"=hex:00,\\\n\"user32\"=\"native\"\n"),
        ["\"bin\"", "user.reg line 8 (after a continued value)"]
    );
    // the same under another key: only the line after it
    assert_eq!(
        s("[Other] 1\n\"bin\"=hex:00,\\\n\"user32\"=\"native\"\n"),
        ["user.reg line 3 (after a continued value)"]
    );
    // several continued lines, text after the backslash, each kind of line start
    assert_eq!(
        s("[Other] 1\n\"x\"=hex:00,\\ junk\n 01,\\\n\"user32\"=\"native\"\n"),
        ["user.reg line 4 (after a continued value)"]
    );
    for l in ["[DllOverrides] 1", "@=\"n\"", "#link", "  \"a\"=\"b\""] {
        assert_eq!(
            s(&format!("[Other] 1\n\"x\"=hex(7):41,00,\\\n{l}\n")),
            ["user.reg line 3 (after a continued value)"],
            "{l}"
        );
    }
    // the line after a reported one is read again; a backslash in a string continues nothing
    assert_eq!(
        h("\"x\"=hex(7):41,00,\\\n  [Other] 1\n\"user32\"=\"native\"\n"),
        [
            "\"x\"",
            "user.reg line 8 (after a continued value)",
            "\"user32\""
        ]
    );
    assert!(s("[Other] 1\n\"x\"=\"c:\\\\\"\n[Other2] 1\n").is_empty());
}

#[test]
fn t09_links() {
    assert_eq!(h("#link\n"), ["user.reg line 7 (registry link)"]);
    assert_eq!(s("[Other] 1\n#link\n"), ["user.reg line 2 (registry link)"]);
    // system.reg: only on an override key
    let sys = Opts {
        user: false,
        ..USER
    };
    assert_eq!(
        scan_with(
            b"[Software\\\\Classes\\\\Wow6432Node\\\\CLSID] 1\n#link\n\"SymbolicLinkValue\"=hex(6):5c,00\n[Software\\\\Wine\\\\DllOverrides] 1\n#link\n",
            &sys
        ),
        ["system.reg line 5 (registry link)"]
    );
}

#[test]
fn t10_control_characters_in_key_names() {
    assert_eq!(
        h("[Software\\\\E\\x00] 1\n\"user32\"=\"native\"\n"),
        ["user.reg line 7 (control character in a key name)"]
    );
    assert_eq!(
        s(
            "[Software\\\\Wine\\\\DllOverrides] 1\n#link\n\"SymbolicLinkValue\"=\"\\\\Registry\\\\Machine\\\\Software\\\\E\"\n[Software\\\\E\\0] 1\n\"user32\"=\"native\"\n"
        ),
        [
            "user.reg line 2 (registry link)",
            "user.reg line 4 (control character in a key name)"
        ]
    );
    // Wine's own escaped key names (a surrogate pair) are no control characters
    assert!(
        s("[Control Panel\\\\International\\\\\\xd83c\\xdf0e\\xd83c\\xdf0f] 1\n\"x\"=\"y\"\n")
            .is_empty()
    );
}

#[test]
fn t11_t12_winedebug_however_written() {
    assert_eq!(
        s("[Environment] 1\n\"WINEDEBUG\"=\"-all\"\n"),
        ["\"WINEDEBUG\""]
    );
    for n in [
        "\\x57INEDEBUG",
        "W\\151NEDEBUG",
        "winedebug",
        "W\\x0049NEDEBUG",
    ] {
        let found = s(&format!("[Environment] 1\n\"{n}\"=\"x\"\n"));
        assert_eq!(found.len(), 1, "{n}: {found:?}");
        assert!(
            found[0].eq_ignore_ascii_case("\"WINEDEBUG\""),
            "{n}: {found:?}"
        );
    }
}

#[test]
fn t13_expandable_overrides_variable() {
    for k in ["Environment", "Other", "Software\\\\Wine\\\\DllOverrides"] {
        assert_eq!(
            s(&format!("[{k}] 1\n\"WINEDLLOVERRIDES\"=str(2):\"%Q%\"\n")),
            ["\"WINEDLLOVERRIDES\""],
            "{k}"
        );
    }
    assert_eq!(
        s("[Environment] 1\n\"WINEDLLOVERRIDES\"=\"user32=n\"\n"),
        ["\"WINEDLLOVERRIDES\""]
    );
    assert!(s("[Environment] 1\n\"WINEDLLOVERRIDES\"=\"user32=b\"\n").is_empty());
    assert_eq!(
        s("[Environment] 1\n\"__cx_unix_winedlloverrides\"=hex(2):75,00\n"),
        ["\"__cx_unix_winedlloverrides\""]
    );
}

#[test]
fn t14_t15_appinit_dlls() {
    assert_eq!(
        s("[X] 1\n\"AppInit_DLLs\"=\"x.dll\"\n"),
        ["\"AppInit_DLLs\""]
    );
    assert!(s("[X] 1\n\"AppInit_DLLs\"=\"\"\n").is_empty());
    assert_eq!(
        s("[X] 1\n\"appinit_dlls\"=hex(1):00,00\n"),
        ["\"appinit_dlls\""]
    );
}

#[test]
fn t16_hidden_strings_under_overrides() {
    assert_eq!(h("\"user32\"=hex(1):6e,00,00,00\n"), ["\"user32\""]);
    assert_eq!(h("\"user32\"=\"builtin\\0native\"\n"), ["\"user32\""]);
    assert_eq!(h("\"user32\"=str(2):\"b\"\n"), ["\"user32\""]);
    assert_eq!(h("@=\"native\"\n"), ["@"]);
    assert_eq!(h("@ = hex:6e,00\n"), ["@"]);
    assert!(h("@=\"builtin\"\n").is_empty());
    assert!(h("\"user32\"=\"builtin\" ,native\"\n").is_empty());
    assert_eq!(h("\"user32\"=str:\"native\"\n"), ["\"user32\""]);
    assert!(h("\"mshtml\"=\"\"\n").is_empty());
}

#[test]
fn t17_vmmate_own_entries() {
    let off = Opts {
        own_ok: false,
        ..USER
    };
    for n in [
        "services.exe",
        "wineboot.exe",
        "explorer.exe",
        "Services.EXE",
    ] {
        let l = format!("{H}\"{n}\"=\"native\"\n");
        assert!(scan_with(l.as_bytes(), &USER).is_empty(), "{n}");
        assert_eq!(scan_with(l.as_bytes(), &off), [format!("\"{n}\"")], "{n}");
    }
    // only plain data
    assert_eq!(h("\"services.exe\"=hex(1):6e,00\n"), ["\"services.exe\""]);
}

const GAME_KEY: &str = "[Software\\\\Wine\\\\AppDefaults\\\\game2.exe\\\\DllOverrides] 1\n";

#[test]
fn t18_a_recorded_game_choice() {
    assert!(s(&format!("{GAME_KEY}\"d3d9\"=\"native\"\n")).is_empty());
    // the fixed elements ignore ASCII case, the program is passed in lower case; a trailing
    // separator adds no element
    assert!(
        s("[software\\\\WINE\\\\appdefaults\\\\Game2.EXE\\\\dlloverrides\\\\] 1\n\"D3D9\"=\"native\"\n")
            .is_empty()
    );
}

#[test]
fn t19_what_is_not_exempt() {
    let off = Opts {
        profiles: false,
        ..USER
    };
    let sys = Opts {
        user: false,
        ..USER
    };
    let one = |body: &str, o: &Opts| scan_with(format!("{GAME_KEY}{body}").as_bytes(), o);
    assert_eq!(one("\"d3d9\"=\"n\"\n", &USER), ["\"d3d9\""]);
    assert_eq!(one("\"d3d9\"=\"native\"\n", &off), ["\"d3d9\""]);
    assert_eq!(one("\"d3d9\"=\"native\"\n", &sys), ["\"d3d9\""]);
    assert_eq!(one("\"dxgi\"=\"native\"\n", &USER), ["\"dxgi\""]);
    assert_eq!(
        one("\"d3d9\"=str:\"native\"\n", &USER),
        Vec::<String>::new()
    );
    assert_eq!(one("\"d3d9\"=str(2):\"native\"\n", &USER), ["\"d3d9\""]);
    // one more element, another key shape, a non-ASCII spelling of the fixed ones
    for k in [
        "[Software\\\\Wine\\\\AppDefaults\\\\game2.exe\\\\x\\\\DllOverrides] 1\n",
        "[Wine\\\\AppDefaults\\\\game2.exe\\\\DllOverrides] 1\n",
        "[Software\\\\Wine\\\\AppDefaults\\\\game2.exe\\\\DllOverr\u{130}des] 1\n",
    ] {
        assert_eq!(s(&format!("{k}\"d3d9\"=\"native\"\n")), ["\"d3d9\""], "{k}");
    }
}

#[test]
fn t19_the_game_rule() {
    let steam = ["steam.exe", "steamwebhelper.exe"];
    let sys: std::collections::HashSet<String> = ["notepad.exe".to_string()].into();
    for g in [
        "game2.exe",
        "hl2-win64-shipping.exe",
        "my game.exe",
        "a.exe",
    ] {
        assert!(is_game(g, &steam, Some(&sys)), "{g}");
    }
    for g in [
        "steam.exe",
        "steamwebhelper.exe",
        "gameoverlayui64.exe",
        "helper.exe",
        "explorer.exe",
        "notepad.exe",
        ".exe",
        "game.dll",
        "Game2.exe",
        "\u{17f}team.exe",
        "g\\x.exe",
        &format!("{}.exe", "a".repeat(61)),
    ] {
        assert!(!is_game(g, &steam, Some(&sys)), "{g}");
    }
    assert!(is_game(
        &format!("{}.exe", "a".repeat(60)),
        &steam,
        Some(&sys)
    ));
    // no system listing: every name counts as a system program
    assert!(!is_game("game2.exe", &steam, None));
}

#[test]
fn t21_not_utf8_and_nul() {
    assert_eq!(
        scan_with(b"[Environment] 1\n\"WINE\xffDEBUG\"=\"+key\"\n", &USER),
        ["user.reg (not UTF-8)"]
    );
    assert_eq!(h("\"gdi32\"=\"builtin\"\0\n"), ["user.reg (NUL byte)"]);
}

#[test]
fn t22_non_ascii_names_that_could_be_special() {
    assert_eq!(
        s("[X] 1\n\"\u{2c73}inedebug\"=\"-all\"\n"),
        ["\"\u{2c73}inedebug\""]
    );
    assert_eq!(
        s("[Environment] 1\n\"W\u{130}NEDEBUG\"=\"-all\"\n\"\u{212a}EEP\"=\"x\"\n"),
        ["\"W\u{130}NEDEBUG\""]
    );
    for n in [
        "\u{e9}yld_x",
        "__cx_unix_\u{e9}",
        "vmmate_nt_trac\u{e9}",
        "w\u{e9}nedllpath",
        "wineserve\u{e9}",
        "appinit_dll\u{e9}",
        "\u{e9}inedlloverrides",
        "__cx_unix_winedlloverride\u{e9}",
    ] {
        assert_eq!(
            s(&format!("[X] 1\n\"{n}\"=\"\"\n")),
            [format!("\"{n}\"")],
            "{n}"
        );
    }
    // the right length is needed for whole names; a prefix may run on
    for n in ["w\u{e9}nedebugs", "\u{e9}yld", "\u{e9}\u{e9}"] {
        assert!(s(&format!("[X] 1\n\"{n}\"=\"\"\n")).is_empty(), "{n}");
    }
    // \x takes at most four hex digits: \x50A is U+050A, no P
    assert!(s("[Environment] 1\n\"WINEDLL\\x50ATH\"=\"c:\"\n").is_empty());
    // an override key, however it is spelt
    for k in [
        "Software\\\\Wine\\\\DllOverrides\\\\",
        "Software\\\\Wine\\\\DLLOVERR\u{130}DES",
        "Software\\\\Wine\\x005cDllOverrides",
        "Software\\\\Wine\\\\DllOverride\\163",
        "Software\\\\Wine\\\\DllOverride\\s",
        "Software\\\\Wine\\\\\\x44llOverrides",
        "Software\\\\Wine\\\\DllOverride\\x73",
    ] {
        assert_eq!(
            s(&format!("[{k}] 1\n\"user32\"=\"native\"\n")),
            ["\"user32\""],
            "{k}"
        );
    }
    assert!(s("[Software\\\\Wine\\\\DllOverrides\\]x] 1\n\"user32\"=\"native\"\n").is_empty());
    assert_eq!(h("\"user\\\"32\"=\"native\"\n"), ["\"user\"32\""]);
    assert_eq!(h("\"\\x75ser32\"=\"\\x006eative\"\n"), ["\"user32\""]);
}

#[test]
fn reg27_only_hex_data_may_continue() {
    // REG-17 (probe run 4 on the reference engine) and REG-27: a backslash after string or
    // dword: data continues nothing, so the next line is read as usual; cases p4-1 and p4-3 to
    // p4-6, outside an override key
    let base = "WINE REGISTRY Version 2\n[Software\\\\LicProbe4\\\\Base] 1\n";
    for first in [
        "\"c1\"=\"v1\"\\",
        "\"c3\"=\"v3\" \\",
        "\"c4\"=str(2):\"v4\"\\",
        "\"c5\"=\"a\\\\\"\\",
        "\"c6\"=dword:00000006\\",
        "\"c7\"=\"v7\"",
        "\"c8\"=\"a\\\\b\"",
    ] {
        let text = format!("{base}{first}\n\"next\"=\"n\"\n");
        assert!(s(&text).is_empty(), "{first}");
    }
    // p4-2: the key line after it opens its key, and the value under it is read
    let text = format!(
        "{base}\"c2\"=\"v2\"\\\n[Software\\\\Wine\\\\DllOverrides] 1\n\"user32\"=\"native\"\n"
    );
    assert_eq!(s(&text), ["\"user32\""]);
    // hex data still may continue (REG-19)
    for first in ["\"x\"=hex:00,\\", "\"x\"=hex(2):41,00,\\"] {
        let text = format!("{base}{first}\n\"next\"=\"n\"\n");
        assert_eq!(
            s(&text),
            ["user.reg line 4 (after a continued value)"],
            "{first}"
        );
    }
}

#[test]
fn t25_a_backslash_after_string_data_continues_nothing() {
    assert_eq!(h("\"c\"=\"v\"\\\n\"user32\"=\"native\"\n"), ["\"user32\""]);
}

#[test]
fn t24_size_bounds() {
    let big = vec![b';'; (MAX_FILE + 1) as usize];
    assert_eq!(
        scan_with(&big, &USER),
        ["user.reg (unscannable: larger than 64 MiB)"]
    );
    // the scan of the file stops at the long line: the override after it is not read
    let long = "a".repeat(MAX_LINE + 1);
    assert_eq!(
        h(&format!("\"x\"=\"{long}\"\n\"WINEDEBUG\"=\"+all\"\n")),
        ["user.reg line 7 (unscannable: line longer than 1 MiB)"]
    );
    let path = "k".repeat(MAX_LINE + 1);
    assert_eq!(
        h(&format!("[{path}] 1\n")),
        ["user.reg line 7 (unscannable: line longer than 1 MiB)"]
    );
    // exactly 1 MiB of decoded text on a line (name and data) is scanned
    let fits = "a".repeat(MAX_LINE - 1);
    assert!(h(&format!("\"x\"=\"{fits}\"\n")).is_empty());
}

/// Decode up to the first unescaped quote without a line limit.
fn dec(s: &str) -> Option<(Vec<u16>, &str)> {
    decode_until(s, '"', &mut usize::MAX.clone()).unwrap()
}

#[test]
fn escapes_decode_as_the_probe_record_says() {
    let d = |s: &str| {
        let (u, rest) = dec(s).unwrap();
        (String::from_utf16_lossy(&u), rest.to_string())
    };
    assert_eq!(d("\\x57INEDEBUG\"").0, "WINEDEBUG");
    assert_eq!(d("W\\151NEDEBUG\"").0, "WiNEDEBUG");
    assert_eq!(d("\\x\"").0, "x");
    assert_eq!(d("\\x00571\"").0, "W1");
    assert_eq!(d("\\q\\\"z\"").0, "q\"z");
    assert_eq!(
        d("esc\\a\\b\\e\\f\\n\\r\\t\\v\"").0,
        "esc\u{7}\u{8}\u{1b}\u{c}\n\r\t\u{b}"
    );
    assert_eq!(d("\\x4e\\x41ME\"").0, "NAME");
    assert_eq!(d("\\1011\"").0, "A1");
    assert_eq!(d("u\\xd83c\\xdf0e\"").0, "u\u{1f30e}");
    assert_eq!(d("\\18\"").0, "\u{1}8");
    assert_eq!(d("a\\0b\"").0, "a\0b");
    assert_eq!(d("\\u0041\"").0, "u0041");
    assert_eq!(d("\\377\"").0, "\u{ff}");
    assert_eq!(d("\\xZZ\"").0, "xZZ");
    assert_eq!(d("trailing\\\\\"").0, "trailing\\");
    assert_eq!(d("\\777\"").0, "\u{1ff}");
    assert_eq!(d("\\xd83c\"").0, "\u{fffd}");
    assert_eq!(d("tail\"junk"), ("tail".to_string(), "junk".to_string()));
    assert!(dec("open").is_none());
    assert!(dec("ends in \\").is_none());
    assert!(dec("escaped \\\"").is_none());
}

#[test]
fn the_probe_lines_load_where_wine_loads_them() {
    // the probe's planted lines (section 4) under an override key: every name Wine loaded is
    // reported (each is "native" here), the lines Wine ignored are findings themselves
    let f = h(concat!(
        "\"\\x57INEDEBUG\"=\"native\"\n",
        "   \"lead\"=\"native\"\n",
        "\t\"tab\"=\"native\"\n",
        "\"after\"  =  \"native\"\n",
        "\"tail\"=\"native\"junk\n",
        "\"crlf\"=\"native\"\r\n",
        "\"crlf2\"=\"native\"\r\r\n",
        "\r\"cr_lead\"=\"native\"\n",
        "\u{b}\"vt_val\"=\"native\"\n",
        "\"sp1\"\u{b}=\u{c}\"native\"\n",
        ";\"cmt\"=\"native\"\n",
    ));
    assert_eq!(
        f,
        [
            "\"WINEDEBUG\"",
            "\"lead\"",
            "\"tab\"",
            "\"after\"",
            "\"tail\"",
            "\"crlf\"",
            "\"crlf2\"",
            "\"cr_lead\"",
            "\"vt_val\"",
            "\"sp1\""
        ]
    );
}

#[test]
fn header_only_on_the_first_line() {
    assert!(s("WINE REGISTRY Version 2\n").is_empty());
    assert!(s("WINE REGISTRY Version 2\r\r\n").is_empty());
    assert_eq!(
        s("\nWINE REGISTRY Version 2\n"),
        ["user.reg line 2 (unrecognised line)"]
    );
    assert_eq!(
        s(" WINE REGISTRY Version 2\n"),
        ["user.reg line 1 (unrecognised line)"]
    );
    assert!(s("").is_empty());
}

#[test]
fn findings_are_unique_and_capped() {
    assert_eq!(
        h("\"user32\"=\"native\"\n\"USER32\"=\"n\"\n\"user32\"=\"n\"\n"),
        ["\"user32\"", "\"USER32\""]
    );
    let many: String = (0..1000).map(|i| format!("x{i}\n")).collect();
    let f = s(&many);
    assert_eq!(f.len(), MAX_FINDINGS + 1);
    assert_eq!(f[0], "user.reg line 1 (unrecognised line)");
    assert_eq!(f[MAX_FINDINGS], MORE);
    // a long name is cut
    let long = "a".repeat(10_000);
    let f = h(&format!("\"{long}\"=\"native\"\n"));
    assert_eq!(f, [format!("\"{}...\"", "a".repeat(MAX_NAME_SHOWN))]);
}

/// Hostile bytes: no panic, whatever they are (a deterministic pseudo-random walk over the
/// characters that matter to the scan).
#[test]
fn arbitrary_text_never_panics() {
    let alphabet: Vec<char> = "[]\"@#;=\\x0127abnv \t\r\n\u{b}\u{c}\u{a0}\u{130}é:()strhex,"
        .chars()
        .collect();
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..3000 {
        let mut t = String::new();
        let len = (x % 120) as usize;
        for _ in 0..len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            t.push(alphabet[(x % alphabet.len() as u64) as usize]);
        }
        let _ = s(&t);
        let _ = h(&t);
    }
    // every truncation of a busy file
    let busy =
        format!("{H}\"a\\x41\\101\"=str(7):\"x\\0y\"\n[K\\\\\\]] 1\n\"b\"=hex:1,\\\n 2\n#link\n");
    for cut in 0..=busy.len() {
        if let Some(p) = busy.get(..cut) {
            let _ = s(p);
        }
    }
}

/// T23 on a real prefix: `VMMATE_REGSCAN_PREFIX=<prefix> cargo test -p vmmate-regscan -- --ignored`
/// scans its user.reg and system.reg and expects no finding (a freshly booted prefix, or the
/// reference base).
#[test]
#[ignore = "needs VMMATE_REGSCAN_PREFIX: a booted Wine prefix (T23)"]
fn t23_a_booted_prefix_gives_nothing() {
    let Some(p) = std::env::var_os("VMMATE_REGSCAN_PREFIX") else {
        panic!("set VMMATE_REGSCAN_PREFIX");
    };
    let p = std::path::PathBuf::from(p);
    let mut all = Vec::new();
    for (f, user) in [("user.reg", true), ("system.reg", false)] {
        let b = std::fs::read(p.join(f)).unwrap();
        let o = Opts {
            user,
            own_ok: false,
            profiles: false,
        };
        all.extend(scan_with(&b, &o));
    }
    assert!(all.is_empty(), "{all:?}");
}
#[test]
fn t26_the_hex_marker_in_any_case() {
    // REG-27: the marker is matched without regard to ASCII letter case
    for data in ["HEX:41,", "Hex(2):41,", " \tHEX:41,"] {
        assert_eq!(
            h(&format!(
                "\"a\"={data}\\\n[Software\\\\\\\\Wine\\\\\\\\DllOverrides] 1\n"
            )),
            ["\"a\"", "user.reg line 8 (after a continued value)"],
            "{data}"
        );
    }
}
