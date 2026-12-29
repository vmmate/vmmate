//! Valve's text KeyValues, the format of the Windows client's `steamapps/appmanifest_<id>.acf`,
//! `steamapps/libraryfolders.vdf` and Mac Steam's `config/loginusers.vdf`: quoted or bare
//! tokens, `{` `}` for nested maps, `//` comments and `[$COND]` conditionals (ignored). The
//! client's files came from the guest and are read as hostile: bounded, no panics, unknown
//! escapes kept as written.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kv {
    Str(String),
    Map(Vec<(String, Kv)>),
}

impl Kv {
    /// The value of key `k` (ASCII case-insensitive) when this is a map.
    pub fn get(&self, k: &str) -> Option<&Kv> {
        match self {
            Kv::Map(m) => m
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(k))
                .map(|(_, v)| v),
            Kv::Str(_) => None,
        }
    }

    pub fn str(&self, k: &str) -> Option<&str> {
        match self.get(k)? {
            Kv::Str(s) => Some(s),
            Kv::Map(_) => None,
        }
    }

    pub fn entries(&self) -> &[(String, Kv)] {
        match self {
            Kv::Map(m) => m,
            Kv::Str(_) => &[],
        }
    }
}

/// The largest text read.
pub const MAX_BYTES: usize = 4 << 20;
const MAX_DEPTH: usize = 16;

#[derive(Debug, PartialEq, Eq)]
enum Tok {
    Open,
    Close,
    S(String),
}

fn tokens(t: &str) -> Option<Vec<Tok>> {
    let mut out = Vec::new();
    let mut it = t.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            c if c.is_whitespace() => {}
            '{' => out.push(Tok::Open),
            '}' => out.push(Tok::Close),
            '/' if it.peek() == Some(&'/') => {
                for c in it.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '[' => {
                // a conditional like [$WIN32]: skipped
                for c in it.by_ref() {
                    if c == ']' {
                        break;
                    }
                }
            }
            '"' => {
                let mut s = String::new();
                loop {
                    match it.next()? {
                        '"' => break,
                        '\\' => match it.next()? {
                            'n' => s.push('\n'),
                            't' => s.push('\t'),
                            '\\' => s.push('\\'),
                            '"' => s.push('"'),
                            o => {
                                s.push('\\');
                                s.push(o);
                            }
                        },
                        c => s.push(c),
                    }
                }
                out.push(Tok::S(s));
            }
            c => {
                let mut s = String::from(c);
                while let Some(&n) = it.peek() {
                    if n.is_whitespace() || matches!(n, '{' | '}' | '"') {
                        break;
                    }
                    s.push(n);
                    it.next();
                }
                out.push(Tok::S(s));
            }
        }
    }
    Some(out)
}

fn map(t: &[Tok], at: &mut usize, depth: usize, top: bool) -> Option<Vec<(String, Kv)>> {
    if depth > MAX_DEPTH {
        return None;
    }
    let mut out = Vec::new();
    loop {
        match t.get(*at) {
            None if top => return Some(out),
            None => return None,
            Some(Tok::Close) if !top => {
                *at += 1;
                return Some(out);
            }
            Some(Tok::S(k)) => {
                *at += 1;
                let v = match t.get(*at)? {
                    Tok::S(v) => {
                        *at += 1;
                        Kv::Str(v.clone())
                    }
                    Tok::Open => {
                        *at += 1;
                        Kv::Map(map(t, at, depth + 1, false)?)
                    }
                    Tok::Close => return None,
                };
                out.push((k.clone(), v));
            }
            Some(_) => return None,
        }
    }
}

/// The document as a map of its top-level keys (an ACF: one key, `AppState`). None when it is
/// malformed or too large.
pub fn parse(text: &str) -> Option<Kv> {
    if text.len() > MAX_BYTES {
        return None;
    }
    let t = tokens(text.strip_prefix('\u{feff}').unwrap_or(text))?;
    let mut at = 0;
    Some(Kv::Map(map(&t, &mut at, 0, true)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_appmanifest_parses() {
        let t = "\"AppState\"\n{\n\t\"appid\"\t\t\"480\"\n\t\"name\"\t\t\"Spacewar \\\"X\\\"\"\n\t\"StateFlags\"\t\t\"4\"\n\t\"installdir\"\t\t\"Spacewar\"\n\t\"UserConfig\"\n\t{\n\t\t\"language\"\t\t\"english\"\n\t}\n}\n";
        let v = parse(t).unwrap();
        let a = v.get("appstate").unwrap();
        assert_eq!(a.str("AppID"), Some("480"));
        assert_eq!(a.str("name"), Some("Spacewar \"X\""));
        assert_eq!(
            a.get("UserConfig").unwrap().str("language"),
            Some("english")
        );
    }

    #[test]
    fn comments_conditionals_and_bare_tokens() {
        let v = parse("// hi\nroot { a 1 [$WIN32] b \"c d\" // tail\n }").unwrap();
        let r = v.get("root").unwrap();
        assert_eq!(r.str("a"), Some("1"));
        assert_eq!(r.str("b"), Some("c d"));
    }

    #[test]
    fn malformed_text_is_none_without_panics() {
        for t in [
            "\"a\" {",
            "\"a\"",
            "}",
            "\"a\" }",
            "{",
            "\"unterminated",
            "a { b { } ",
        ] {
            assert_eq!(parse(t), None, "{t:?}");
        }
        let deep = "a {".repeat(40) + &"}".repeat(40);
        assert_eq!(parse(&deep), None);
        assert_eq!(parse(""), Some(Kv::Map(vec![])));
        let mut x: u32 = 12345;
        for _ in 0..20_000 {
            let s: String = (0..(x % 30))
                .map(|i| {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12345 + i);
                    ['"', '{', '}', 'a', ' ', '\\', '/', '[', ']', '\n'][(x >> 16) as usize % 10]
                })
                .collect();
            let _ = parse(&s);
        }
    }
}
