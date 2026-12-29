//! Valve's binary KeyValues as Mac Steam writes `userdata/<id>/config/shortcuts.vdf` (the non-Steam games
//! of "Add a Non-Steam Game", and of vmmate's planned "Add to Mac Steam"). Read only: this crate never
//! writes the person's Steam files. Types: 0x00 block, 0x01 string, 0x02 int32, 0x08 end of block.

#[derive(Debug, Clone, PartialEq)]
pub enum BValue {
    Str(String),
    Int(i32),
    Obj(Vec<(String, BValue)>),
}

impl BValue {
    pub fn get(&self, key: &str) -> Option<&BValue> {
        match self {
            BValue::Obj(v) => v
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            BValue::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn int(&self, key: &str) -> Option<i32> {
        match self.get(key)? {
            BValue::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn children(&self) -> &[(String, BValue)] {
        match self {
            BValue::Obj(v) => v,
            _ => &[],
        }
    }
}

struct R<'a> {
    b: &'a [u8],
    i: usize,
    nodes: usize,
}

impl R<'_> {
    fn cstr(&mut self) -> Result<String, String> {
        let rest = self.b.get(self.i..).ok_or("eof")?;
        let n = rest
            .iter()
            .position(|&c| c == 0)
            .ok_or("unterminated string")?;
        self.i += n + 1;
        Ok(String::from_utf8_lossy(&rest[..n]).into_owned())
    }

    fn block(&mut self, depth: usize) -> Result<Vec<(String, BValue)>, String> {
        if depth > super::vdf::MAX_DEPTH {
            return Err("too deep".into());
        }
        let mut out = Vec::new();
        loop {
            let t = *self.b.get(self.i).ok_or("eof in block")?;
            self.i += 1;
            if t == 0x08 {
                return Ok(out);
            }
            self.nodes += 1;
            if self.nodes > super::vdf::MAX_NODES {
                return Err("too many nodes".into());
            }
            let key = self.cstr()?;
            let v = match t {
                0x00 => BValue::Obj(self.block(depth + 1)?),
                0x01 => BValue::Str(self.cstr()?),
                0x02 => {
                    let s = self.b.get(self.i..self.i + 4).ok_or("eof in int")?;
                    self.i += 4;
                    BValue::Int(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
                }
                other => return Err(format!("type {other:#x} at {}", self.i - 1)),
            };
            out.push((key, v));
        }
    }
}

/// The file's top-level pairs (a trailing extra 0x08, which Steam writes, is accepted).
pub fn parse(b: &[u8]) -> Result<BValue, String> {
    let mut r = R { b, i: 0, nodes: 0 };
    let mut out = Vec::new();
    while r.i < b.len() && b[r.i] != 0x08 {
        let t = b[r.i];
        r.i += 1;
        let key = r.cstr()?;
        if t != 0x00 {
            return Err(format!("top-level type {t:#x}"));
        }
        out.push((key, BValue::Obj(r.block(1)?)));
    }
    Ok(BValue::Obj(out))
}

#[cfg(test)]
pub(crate) fn shortcut_file(entries: &[(&str, &str, Option<i32>)]) -> Vec<u8> {
    let mut b = vec![0x00];
    b.extend_from_slice(b"shortcuts\0");
    for (i, (name, exe, appid)) in entries.iter().enumerate() {
        b.push(0x00);
        b.extend_from_slice(format!("{i}\0").as_bytes());
        if let Some(a) = appid {
            b.push(0x02);
            b.extend_from_slice(b"appid\0");
            b.extend_from_slice(&a.to_le_bytes());
        }
        for (k, v) in [("AppName", *name), ("Exe", *exe), ("StartDir", "\"/x\"")] {
            b.push(0x01);
            b.extend_from_slice(k.as_bytes());
            b.push(0);
            b.extend_from_slice(v.as_bytes());
            b.push(0);
        }
        b.push(0x00);
        b.extend_from_slice(b"tags\0");
        b.push(0x08);
        b.push(0x08);
    }
    b.extend_from_slice(&[0x08, 0x08]);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_shortcuts_and_rejects_garbage() {
        let f = shortcut_file(&[(
            "Spacewar",
            "\"/Users/x/Applications/vmmate/Spacewar.app\"",
            Some(-123),
        )]);
        let v = parse(&f).unwrap();
        let e = &v.get("shortcuts").unwrap().children()[0].1;
        assert_eq!(e.str("appname"), Some("Spacewar"));
        assert_eq!(e.int("appid"), Some(-123));
        for n in 0..f.len() {
            let _ = parse(&f[..n]);
        }
        assert!(parse(&[0x00, b'a', 0, 0x07, b'k', 0]).is_err());
    }
}
