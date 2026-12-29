//! "Report a Problem…": the address of the public report form on GitHub, with the fields filled in
//! that the person would otherwise have to look up. The app sends nothing itself, but GitHub gets
//! the filled-in fields when the page opens, so only what the person was told goes in: never a
//! log, a path, an account name or a window title.

use crate::cli::run_text;

/// The form (`.github/ISSUE_TEMPLATE/problem.yml` in the public repository; field ids `app`,
/// `version`, `mac`).
pub const FORM: &str = "https://github.com/vmmate/vmmate/issues/new?template=problem.yml";

/// NFKD decomposition of `s` (through Foundation on macOS; unchanged elsewhere).
fn decompose(s: &str) -> String {
    #[cfg(target_os = "macos")]
    {
        objc2_foundation::NSString::from_str(s)
            .decomposedStringWithCompatibilityMapping()
            .to_string()
    }
    #[cfg(not(target_os = "macos"))]
    {
        s.to_string()
    }
}

/// Combining marks removed after NFKD and lowercasing.
fn is_combining_mark(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

/// `s` in lower case without accents, with letters that do not decompose folded to ASCII.
fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in decompose(s).to_lowercase().chars() {
        if is_combining_mark(c) {
            continue;
        }
        match c {
            'ø' => out.push('o'),
            'ł' => out.push('l'),
            'đ' => out.push('d'),
            'ı' => out.push('i'),
            'ß' => out.push_str("ss"),
            'æ' => out.push_str("ae"),
            'œ' => out.push_str("oe"),
            c => out.push(c),
        }
    }
    out
}

/// A program's name as it may go into a public report: one line of at most 64 characters. None
/// when it is empty or could tell who the person is: it looks like a path or an address, or it
/// has a word or joined name of `people` (the account's short and full name) in it.
pub fn public_name(name: &str, people: &[String]) -> Option<String> {
    let line: String = name
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !crate::apps::is_format_char(*c))
        .collect();
    let line = line.trim();
    if line.is_empty()
        || line.contains(['\\', '@', '~'])
        || line.contains(":/")
        || line.starts_with('/')
        || line.to_ascii_lowercase().contains("/users/")
    {
        return None;
    }
    let folded = fold(line);
    let joined: String = folded.chars().filter(|c| c.is_alphanumeric()).collect();
    let own: Vec<&str> = folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let hits = |cand: &str| {
        if cand.is_empty() {
            false
        } else if cand.is_ascii() && cand.len() < 3 {
            // a short ASCII word such as "al" is inside many names: only as a word of its own
            own.contains(&cand)
        } else {
            joined.contains(cand)
        }
    };
    let personal = people.iter().any(|p| {
        let pf = fold(p);
        let whole: String = pf.chars().filter(|c| c.is_alphanumeric()).collect();
        hits(&whole) || pf.split(|c: char| !c.is_alphanumeric()).any(hits)
    });
    if personal {
        return None;
    }
    let cut: String = line.chars().take(64).collect();
    Some(cut.trim().to_string())
}

/// RFC 3986 percent-encoding of a query value.
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The form's address. `app` has been through [`public_name`].
pub fn url(version: &str, mac: &str, app: Option<&str>) -> String {
    let mut u = FORM.to_string();
    for (field, value) in [
        ("app", app.unwrap_or("")),
        ("version", version),
        ("mac", mac),
    ] {
        let value: String = value
            .chars()
            .filter(|c| !c.is_control())
            .take(120)
            .collect();
        if !value.trim().is_empty() {
            u.push_str(&format!("&{field}={}", encode(value.trim())));
        }
    }
    u
}

/// "Mac14,2, Apple M2, 24 GB, macOS 27.4": what could be read of it.
pub fn mac_line(
    model: Option<String>,
    chip: Option<String>,
    memory: Option<String>,
    macos: Option<String>,
) -> String {
    let gb = memory
        .and_then(|b| b.parse::<u64>().ok())
        .map(|b| format!("{} GB", b >> 30));
    let os = macos
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| format!("macOS {v}"));
    [model, chip, gb, os]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// [`mac_line`] of this Mac. Its serial number and name are never read.
pub fn this_mac() -> String {
    let sysctl = |key: &str| run_text("/usr/sbin/sysctl", &["-n", key]);
    mac_line(
        sysctl("hw.model"),
        sysctl("machdep.cpu.brand_string"),
        sysctl("hw.memsize"),
        run_text("/usr/bin/sw_vers", &["-productVersion"]),
    )
}

/// The account's short and full name, or None when they can't be read (then no program name goes
/// into a report).
pub fn people() -> Option<Vec<String>> {
    Some(vec![
        run_text("/usr/bin/id", &["-un"])?,
        run_text("/usr/bin/id", &["-F"])?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn people() -> Vec<String> {
        vec!["jdoe".into(), "Jane Al Doering".into()]
    }

    #[test]
    fn the_address_carries_the_form_fields_encoded() {
        assert_eq!(
            url(
                "1.0.0",
                "Mac14,2, Apple M2, 24 GB, macOS 27.4",
                Some("Notepad++ 8.7")
            ),
            "https://github.com/vmmate/vmmate/issues/new?template=problem.yml\
             &app=Notepad%2B%2B%208.7&version=1.0.0\
             &mac=Mac14%2C2%2C%20Apple%20M2%2C%2024%20GB%2C%20macOS%2027.4"
        );
        // a name can't add a field, end the query or leave the site
        let u = url("1", "m", Some("A&title=x#y?z=%41/../ é\u{1F600}\r\n\"'<b>"));
        assert!(u.starts_with(&format!(
            "{FORM}&app=A%26title%3Dx%23y%3Fz%3D%2541%2F..%2F%20"
        )));
        assert_eq!(u.matches('&').count(), 3);
        assert!(
            u.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~%&=?:/".contains(&b))
        );
        // nothing known: the bare form
        assert_eq!(url("", " ", None), FORM);
    }

    #[test]
    fn a_long_name_is_cut_and_the_address_stays_short() {
        let name = public_name(&"\u{1F600}".repeat(5000), &people()).unwrap();
        assert_eq!(name.chars().count(), 64);
        assert!(url(&"9".repeat(5000), &"m".repeat(5000), Some(&name)).len() < 2000);
        assert!(url("1", "m", Some(&"\u{1F600}".repeat(5000))).len() < 2000);
    }

    #[test]
    fn a_name_that_tells_who_the_person_is_stays_out() {
        for n in [
            "jdoe-setup",
            "JDOE_tool",
            "Jane's Tool",
            "doering-1.2",
            "Al Tool",
            "/Users/x/setup",
            "/Users/x",
            "C:\\Users\\x\\setup.exe",
            "C:/Client/setup",
            "file:///USERS/x",
            "https://example.com/x",
            "~/setup",
            "x@example.com",
            "Do\u{308}ering",
            "",
            "\u{200B}\u{202E}\u{FEFF}",
        ] {
            let p = [people(), vec!["Do\u{308}ering".into()]].concat();
            assert_eq!(public_name(n, &p), None, "{n}");
        }
        // a cut to 64 characters must not hide a name at the end
        let long = format!("{}Doering", "x".repeat(60));
        assert_eq!(public_name(&long, &people()), None);
        // non-ASCII short full name, joined account name, non-decomposing letter
        assert_eq!(public_name("王伟的工具", &["王伟".into()]), None);
        assert_eq!(public_name("jane_doe-setup", &["janedoe".into()]), None);
        assert_eq!(public_name("soren_app", &["Søren".into()]), None);
        for n in ["Inkscape", "Notepad++ 8.7", "Alien Arena", "I/O Ninja"] {
            assert_eq!(public_name(n, &people()).as_deref(), Some(n));
        }
        // one line, no direction or invisible characters
        assert_eq!(
            public_name("Ink\u{202E}sc\nape\u{200B}", &people()).as_deref(),
            Some("Inksc ape")
        );
        // an account without a full name
        assert!(public_name("Inkscape", &["jdoe".into(), String::new()]).is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn precomposed_and_decomposed_names_match() {
        assert_eq!(public_name("Jo\u{308}rg-tool", &["Jörg".into()]), None);
        assert_eq!(public_name("Jörg-tool", &["Jo\u{308}rg".into()]), None);
        assert_eq!(public_name("Jose-tool", &["José".into()]), None);
    }

    #[test]
    fn the_mac_line_leaves_out_what_is_unknown() {
        let s = |t: &str| Some(t.to_string());
        assert_eq!(
            mac_line(s("Mac14,2"), s("Apple M2"), s("25769803776"), s("27.4")),
            "Mac14,2, Apple M2, 24 GB, macOS 27.4"
        );
        assert_eq!(mac_line(None, s(""), s("?"), s("27.4")), "macOS 27.4");
        assert_eq!(
            mac_line(s("Mac14,2"), s("Apple M2"), s("25769803776"), s("")),
            "Mac14,2, Apple M2, 24 GB"
        );
        assert!(!mac_line(None, None, None, s("")).contains("macOS"));
        assert_eq!(mac_line(None, None, None, None), "");
    }

    /// What this Mac would really send: no account name, no home folder, no computer name.
    #[cfg(target_os = "macos")]
    #[test]
    fn this_macs_address_has_nothing_private_in_it() {
        let mac = this_mac();
        assert!(mac.contains("macOS "), "{mac}");
        let u = url("1.0.0", &mac, None).to_lowercase();
        let people = super::people().unwrap();
        for p in people.iter().filter(|p| p.chars().count() > 2) {
            assert!(!u.contains(&encode(p).to_lowercase()), "{u}");
            assert!(
                !u.contains(&encode(&p.to_lowercase()).to_lowercase()),
                "{u}"
            );
        }
        if let Some(host) = run_text("/usr/sbin/scutil", &["--get", "ComputerName"])
            && !host.is_empty()
        {
            assert!(!u.contains(&encode(&host).to_lowercase()), "{u}");
            assert!(
                !u.contains(&encode(&host.to_lowercase()).to_lowercase()),
                "{u}"
            );
        }
        assert!(!u.contains("users"), "{u}");
    }
}
