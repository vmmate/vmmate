//! A tolerant scanner for XrML licence files (`*.xrm-ms`): each `<r:license licenseId="{...}">` and
//! its `<tm:infoStr name="...">value</tm:infoStr>` pairs. Not an XML parser and no signature or
//! policy evaluation: the store only needs the identifiers a licence declares about itself.
//!
//! Input is untrusted (any program may install any blob): every index is checked, sizes are
//! bounded ([`MAX_LICENSES`], [`MAX_INFO`], [`MAX_VALUE`]), nothing panics.

use crate::guid::Guid;

/// Licences per file (Office's largest group holds 2).
pub const MAX_LICENSES: usize = 4096;
/// infoStr pairs kept per licence (Office's hold about 30).
pub const MAX_INFO: usize = 256;
/// Longest infoStr value kept, in characters (longer ones are dropped, not truncated).
pub const MAX_VALUE: usize = 4096;
/// Longest tag (name plus attributes) looked at, in bytes.
const MAX_TAG: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct License {
    pub id: Guid,
    /// infoStr name -> value, in file order (names are unique per licence in practice; the first
    /// one wins on lookup).
    pub info: Vec<(String, String)>,
}

impl License {
    /// The value of infoStr `name` (ASCII case-insensitive).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.info
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// A GUID-valued infoStr (`productSkuId`, `applicationId`).
    pub fn guid(&self, name: &str) -> Option<Guid> {
        self.get(name).and_then(Guid::parse)
    }
}

/// The text of a licence blob: UTF-16LE (with BOM, or detected by a NUL second byte) or UTF-8
/// (BOM optional); invalid sequences become U+FFFD.
pub fn decode(b: &[u8]) -> String {
    let utf16 = |b: &[u8]| {
        let w: Vec<u16> = b
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&w)
    };
    if let Some(rest) = b.strip_prefix(&[0xff, 0xfe]) {
        utf16(rest)
    } else if let Some(rest) = b.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        String::from_utf8_lossy(rest).into_owned()
    } else if b.len() >= 2 && b[1] == 0 && b[0] != 0 {
        utf16(b)
    } else {
        String::from_utf8_lossy(b).into_owned()
    }
}

/// The licences of a blob, or None when it is not a licence file (no `<...license` element with
/// a GUID `licenseId`).
pub fn parse(b: &[u8]) -> Option<Vec<License>> {
    let text = decode(b);
    let t = text.trim_start();
    if !t.starts_with('<') {
        return None;
    }
    let mut out: Vec<License> = Vec::new();
    let mut pos = 0;
    while let Some(off) = text.get(pos..).and_then(|s| s.find('<')) {
        let start = pos + off + 1;
        let Some(tag) = tag_at(&text, start) else {
            break;
        };
        pos = tag.end;
        match local(tag.name) {
            "license" if !tag.closing => {
                if let Some(id) = tag.attr("licenseId").and_then(|v| Guid::parse(&v)) {
                    if out.len() >= MAX_LICENSES {
                        break;
                    }
                    out.push(License {
                        id,
                        info: Vec::new(),
                    });
                }
            }
            "infoStr" if !tag.closing && !tag.empty => {
                let Some(name) = tag.attr("name") else {
                    continue;
                };
                let rest = text.get(tag.end..).unwrap_or("");
                let raw = rest.find('<').map_or(rest, |i| rest.get(..i).unwrap_or(""));
                if let Some(lic) = out.last_mut()
                    && lic.info.len() < MAX_INFO
                    && raw.chars().count() <= MAX_VALUE
                    && name.chars().count() <= MAX_VALUE
                {
                    lic.info.push((name, unescape(raw.trim())));
                }
                pos = tag.end + raw.len();
            }
            _ => {}
        }
    }
    (!out.is_empty()).then_some(out)
}

struct Tag<'a> {
    name: &'a str,
    attrs: &'a str,
    closing: bool,
    empty: bool,
    /// Byte index after the closing `>`.
    end: usize,
}

impl Tag<'_> {
    /// Attribute `name` (matched on its local part), entity-decoded.
    fn attr(&self, name: &str) -> Option<String> {
        let mut s = self.attrs;
        loop {
            s = s.trim_start();
            let eq = s.find('=')?;
            let key = s.get(..eq)?.trim();
            let after = s.get(eq + 1..)?.trim_start();
            let q = after.chars().next()?;
            if q != '"' && q != '\'' {
                return None;
            }
            let body = after.get(1..)?;
            let close = body.find(q)?;
            let value = body.get(..close)?;
            if local(key) == name {
                return Some(unescape(value));
            }
            s = body.get(close + 1..)?;
        }
    }
}

/// The tag whose name starts at byte `start` (just after `<`); None at the end of the text or
/// past [`MAX_TAG`]. Comments, processing instructions and declarations come back with an
/// empty name.
fn tag_at(text: &str, start: usize) -> Option<Tag<'_>> {
    let rest = text.get(start..)?;
    let mut limit = rest.len().min(MAX_TAG);
    while !rest.is_char_boundary(limit) {
        limit -= 1;
    }
    let window = rest.get(..limit)?;
    let gt = window.find('>')?;
    let inner = window.get(..gt)?;
    let end = start + gt + 1;
    if inner.starts_with('!') || inner.starts_with('?') {
        // a comment may contain '>': skip to its real end
        if inner.starts_with("!--") {
            let close = rest.find("-->")?;
            return Some(Tag {
                name: "",
                attrs: "",
                closing: false,
                empty: true,
                end: start + close + 3,
            });
        }
        return Some(Tag {
            name: "",
            attrs: "",
            closing: false,
            empty: true,
            end,
        });
    }
    let (closing, inner) = match inner.strip_prefix('/') {
        Some(i) => (true, i),
        None => (false, inner),
    };
    let (empty, inner) = match inner.strip_suffix('/') {
        Some(i) => (true, i),
        None => (false, inner),
    };
    let name_end = inner
        .find(|c: char| c.is_whitespace())
        .unwrap_or(inner.len());
    Some(Tag {
        name: inner.get(..name_end)?,
        attrs: inner.get(name_end..)?,
        closing,
        empty,
        end,
    })
}

/// `p:name` -> `name`.
fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// XML's predefined entities and numeric character references; anything else is kept as is.
pub fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(rest.get(..i).unwrap_or(""));
        let tail = rest.get(i..).unwrap_or("");
        let semi = tail.get(..tail.len().min(12)).and_then(|t| t.find(';'));
        let decoded = semi.and_then(|j| {
            let ent = tail.get(1..j)?;
            let c = match ent {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                _ => {
                    let n = if let Some(h) =
                        ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X"))
                    {
                        u32::from_str_radix(h, 16).ok()?
                    } else {
                        ent.strip_prefix('#')?.parse().ok()?
                    };
                    char::from_u32(n)?
                }
            };
            Some((c, j + 1))
        });
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = tail.get(len..).unwrap_or("");
            }
            None => {
                out.push('&');
                rest = tail.get(1..).unwrap_or("");
            }
        }
    }
    out.push_str(rest);
    out
}
