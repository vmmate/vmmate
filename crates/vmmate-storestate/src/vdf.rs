//! Valve's text KeyValues (VDF/ACF: loginusers.vdf, libraryfolders.vdf, appmanifest_*.acf,
//! remotecache.vdf, the client manifest). Guest-written input: bounded depth and node count, every
//! malformed input is an error or a truncated tree, never a panic.

/// A value: a string or a block of pairs (order kept, duplicate keys allowed as in Valve's files).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Obj(Vec<(String, Value)>),
}

pub const MAX_DEPTH: usize = 32;
pub const MAX_NODES: usize = 200_000;

impl Value {
    /// The first child named `key` (case-insensitive, as Steam reads them).
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Obj(v) => v
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v),
            Value::Str(_) => None,
        }
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Value::Str(s) => Some(s),
            Value::Obj(_) => None,
        }
    }

    pub fn num(&self, key: &str) -> Option<u64> {
        self.str(key)?.trim().parse().ok()
    }

    pub fn children(&self) -> &[(String, Value)] {
        match self {
            Value::Obj(v) => v,
            Value::Str(_) => &[],
        }
    }
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
    nodes: usize,
}

enum Tok {
    Str(String),
    Open,
    Close,
}

impl P<'_> {
    fn skip(&mut self) {
        loop {
            while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
                self.i += 1;
            }
            if self.s[self.i..].starts_with(b"//") {
                while self.i < self.s.len() && self.s[self.i] != b'\n' {
                    self.i += 1;
                }
                continue;
            }
            if self.i < self.s.len() && self.s[self.i] == b'[' {
                // a platform conditional ([$WIN32]) after a key or value: ignored, the pair kept
                while self.i < self.s.len() && self.s[self.i] != b']' && self.s[self.i] != b'\n' {
                    self.i += 1;
                }
                self.i = (self.i + 1).min(self.s.len());
                continue;
            }
            return;
        }
    }

    fn tok(&mut self) -> Option<Tok> {
        self.skip();
        let c = *self.s.get(self.i)?;
        match c {
            b'{' => {
                self.i += 1;
                Some(Tok::Open)
            }
            b'}' => {
                self.i += 1;
                Some(Tok::Close)
            }
            b'"' => {
                self.i += 1;
                let mut out = Vec::new();
                while let Some(&b) = self.s.get(self.i) {
                    self.i += 1;
                    match b {
                        b'"' => return Some(Tok::Str(String::from_utf8_lossy(&out).into_owned())),
                        b'\\' => {
                            let e = *self.s.get(self.i)?;
                            self.i += 1;
                            out.push(match e {
                                b'n' => b'\n',
                                b't' => b'\t',
                                other => other,
                            });
                        }
                        _ => out.push(b),
                    }
                }
                None
            }
            _ => {
                let st = self.i;
                while self.i < self.s.len()
                    && !self.s[self.i].is_ascii_whitespace()
                    && !matches!(self.s[self.i], b'{' | b'}' | b'"')
                {
                    self.i += 1;
                }
                Some(Tok::Str(
                    String::from_utf8_lossy(&self.s[st..self.i]).into_owned(),
                ))
            }
        }
    }

    fn block(&mut self, depth: usize, top: bool) -> Result<Vec<(String, Value)>, String> {
        if depth > MAX_DEPTH {
            return Err("too deep".into());
        }
        let mut out = Vec::new();
        loop {
            let key = match self.tok() {
                None if top => return Ok(out),
                None => return Err("unexpected end".into()),
                Some(Tok::Close) if !top => return Ok(out),
                Some(Tok::Close) | Some(Tok::Open) => {
                    return Err(format!("unexpected brace at {}", self.i));
                }
                Some(Tok::Str(k)) => k,
            };
            self.nodes += 1;
            if self.nodes > MAX_NODES {
                return Err("too many nodes".into());
            }
            match self.tok() {
                Some(Tok::Str(v)) => out.push((key, Value::Str(v))),
                Some(Tok::Open) => {
                    let inner = self.block(depth + 1, false)?;
                    out.push((key, Value::Obj(inner)));
                }
                _ => return Err(format!("key {key:?} without a value")),
            }
        }
    }
}

/// The whole file as one object (its top-level pairs).
pub fn parse(text: &str) -> Result<Value, String> {
    let mut p = P {
        s: text.as_bytes(),
        i: 0,
        nodes: 0,
    };
    p.block(0, true).map(Value::Obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_appmanifest_and_escapes() {
        let t = "\"AppState\"\n{\n\t\"appid\"\t\t\"480\"\n\t\"name\" \"Spacewar\" // c\n\t\"StateFlags\"\t\"4\"\n\t\"UserConfig\" { \"language\" \"english\" }\n\t\"path\" \"C:\\\\Program Files\\\\x\" [$WIN32]\n}\n";
        let v = parse(t).unwrap();
        let a = v.get("appstate").unwrap();
        assert_eq!(a.num("APPID"), Some(480));
        assert_eq!(a.str("name"), Some("Spacewar"));
        assert_eq!(
            a.get("UserConfig").unwrap().str("language"),
            Some("english")
        );
        assert_eq!(a.str("path"), Some("C:\\Program Files\\x"));
    }

    #[test]
    fn malformed_input_never_panics() {
        for t in [
            "\"a\" {",
            "}",
            "\"a\"",
            "\"a\" \"b",
            "{{{{",
            "\"a\" { \"b\" }",
            "\"x\\",
            "[",
            "//",
        ] {
            let _ = parse(t);
        }
        let deep = "\"a\" {".repeat(MAX_DEPTH + 2);
        assert!(parse(&deep).is_err());
        assert!(parse("").unwrap().children().is_empty());
    }
}
