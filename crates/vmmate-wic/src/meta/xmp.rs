// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! XMP reader (Wine has none; Windows' item model): the packet's rdf:Description properties as
//! items with schema = namespace URI (VT_LPWSTR), id = local name (VT_LPWSTR), value =
//! VT_LPWSTR text or rdf:resource; rdf:Bag/Seq/Alt values are nested readers whose items are
//! (VT_EMPTY, VT_UI4 index, value), struct values (rdf:parseType="Resource", a nested
//! rdf:Description, child elements or qualifier attributes) nested readers of properties.
//! A small XML reader: UTF-8 only, the five predefined entities and character references, no
//! DTD, at most MAX_DEPTH open elements.

use std::collections::HashMap;
use std::sync::Arc;

use super::{Budget, Error, Format, Item, Reader, Value};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const MAX_DEPTH: usize = 64;

struct El {
    qname: String,
    ns: String,
    local: String,
    attrs: Vec<(String, String, String)>,
    kids: Vec<El>,
    text: String,
}

impl El {
    fn is(&self, ns: &str, local: &str) -> bool {
        self.ns == ns && self.local == local
    }

    fn attr(&self, ns: &str, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.0 == ns && a.1 == local)
            .map(|a| a.2.as_str())
    }

    /// Attributes that are properties (not rdf: syntax or xml:lang).
    fn props(&self) -> impl Iterator<Item = &(String, String, String)> {
        self.attrs.iter().filter(|a| a.0 != RDF && a.0 != XML)
    }
}

pub(crate) fn read(b: &[u8], budget: &mut Budget) -> Result<Reader, Error> {
    let b = b
        .strip_prefix(b"http://ns.adobe.com/xap/1.0/\0")
        .unwrap_or(b);
    let b = b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(b);
    let s = match std::str::from_utf8(b) {
        Ok(s) => s,
        Err(_) if b.starts_with(b"\xff\xfe") || b.starts_with(b"\xfe\xff") => {
            return Err(Error::Unsupported);
        }
        Err(_) => return Err(Error::Corrupt),
    };
    let roots = parse(s, budget)?;
    if roots.is_empty() {
        return Err(Error::Corrupt);
    }
    let mut items = Vec::new();
    let mut todo: Vec<&El> = roots.iter().collect();
    while let Some(e) = todo.pop() {
        if e.is(RDF, "RDF") {
            for d in e.kids.iter().filter(|d| d.is(RDF, "Description")) {
                props_of(d, &mut items, budget)?;
            }
        } else {
            todo.extend(e.kids.iter().rev());
        }
    }
    Ok(Reader {
        format: Format::Xmp,
        items,
    })
}

fn wstr(s: &str, budget: &mut Budget) -> Result<Value, Error> {
    budget.take(s.len())?;
    let mut v = String::new();
    v.try_reserve_exact(s.len()).map_err(|_| Error::TooBig)?;
    v.push_str(s);
    Ok(Value::WStr(v))
}

fn push(items: &mut Vec<Item>, item: Item, budget: &mut Budget) -> Result<(), Error> {
    budget.take(size_of::<Item>())?;
    items.try_reserve(1).map_err(|_| Error::TooBig)?;
    items.push(item);
    Ok(())
}

/// `e`'s property attributes and property elements as items.
fn props_of(e: &El, items: &mut Vec<Item>, budget: &mut Budget) -> Result<(), Error> {
    for (ns, local, v) in e.props() {
        let item = Item {
            schema: wstr(ns, budget)?,
            id: wstr(local, budget)?,
            value: wstr(v, budget)?,
        };
        push(items, item, budget)?;
    }
    for k in &e.kids {
        let item = Item {
            schema: wstr(&k.ns, budget)?,
            id: wstr(&k.local, budget)?,
            value: property(k, budget)?,
        };
        push(items, item, budget)?;
    }
    Ok(())
}

fn property(e: &El, budget: &mut Budget) -> Result<Value, Error> {
    if let Some(r) = e.attr(RDF, "resource") {
        return wstr(r, budget);
    }
    let arrays = [
        ("Bag", Format::XmpBag),
        ("Seq", Format::XmpSeq),
        ("Alt", Format::XmpAlt),
    ];
    for k in &e.kids {
        let Some(&(_, format)) = arrays.iter().find(|a| k.is(RDF, a.0)) else {
            continue;
        };
        let mut items = Vec::new();
        for (i, li) in k.kids.iter().filter(|l| l.is(RDF, "li")).enumerate() {
            let item = Item {
                schema: Value::Empty,
                id: Value::U4(i as u32),
                value: property(li, budget)?,
            };
            push(&mut items, item, budget)?;
        }
        return Ok(Value::Reader(Arc::new(Reader { format, items })));
    }
    let src = if let Some(d) = e.kids.iter().find(|d| d.is(RDF, "Description")) {
        d
    } else if e.attr(RDF, "parseType") == Some("Resource")
        || !e.kids.is_empty()
        || e.props().next().is_some()
    {
        e
    } else {
        return wstr(&e.text, budget);
    };
    let mut items = Vec::new();
    props_of(src, &mut items, budget)?;
    Ok(Value::Reader(Arc::new(Reader {
        format: Format::XmpStruct,
        items,
    })))
}

fn parse(s: &str, budget: &mut Budget) -> Result<Vec<El>, Error> {
    let mut roots = Vec::new();
    let mut stack: Vec<El> = Vec::new();
    let mut scopes = Scopes::default();
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        if !rest.starts_with('<') {
            let end = rest.find('<').unwrap_or(rest.len());
            if let Some(top) = stack.last_mut() {
                unescape(&rest[..end], &mut top.text, budget)?;
            }
            i += end;
        } else if rest.starts_with("<?") {
            i += rest.find("?>").ok_or(Error::Corrupt)? + 2;
        } else if let Some(r) = rest.strip_prefix("<!--") {
            i += 4 + r.find("-->").ok_or(Error::Corrupt)? + 3;
        } else if let Some(r) = rest.strip_prefix("<![CDATA[") {
            let end = r.find("]]>").ok_or(Error::Corrupt)?;
            if let Some(top) = stack.last_mut() {
                budget.take(end)?;
                top.text.push_str(&r[..end]);
            }
            i += 9 + end + 3;
        } else if rest.starts_with("<!") {
            return Err(Error::Unsupported);
        } else if let Some(r) = rest.strip_prefix("</") {
            let (name, r2) = name(r)?;
            let r2 = r2.trim_start();
            if !r2.starts_with('>') {
                return Err(Error::Corrupt);
            }
            let e = stack.pop().ok_or(Error::Corrupt)?;
            if e.qname != name {
                return Err(Error::Corrupt);
            }
            scopes.close();
            attach(e, &mut stack, &mut roots);
            i = s.len() - r2.len() + 1;
        } else {
            let (qname, mut r) = name(&rest[1..])?;
            let mut raw = Vec::new();
            let empty = loop {
                r = r.trim_start();
                if let Some(t) = r.strip_prefix("/>") {
                    r = t;
                    break true;
                }
                if let Some(t) = r.strip_prefix('>') {
                    r = t;
                    break false;
                }
                let (an, t) = name(r)?;
                let t = t
                    .trim_start()
                    .strip_prefix('=')
                    .ok_or(Error::Corrupt)?
                    .trim_start();
                let q = t.chars().next().filter(|&c| c == '"' || c == '\'');
                let q = q.ok_or(Error::Corrupt)?;
                let t = &t[1..];
                let end = t.find(q).ok_or(Error::Corrupt)?;
                let mut v = String::new();
                unescape(&t[..end], &mut v, budget)?;
                raw.push((an, v));
                r = &t[end + 1..];
            };
            i = s.len() - r.len();
            if stack.len() >= MAX_DEPTH {
                return Err(Error::Corrupt);
            }
            scopes.marks.push(scopes.decls.len());
            for (an, v) in &raw {
                let p = if *an == "xmlns" {
                    ""
                } else if let Some(p) = an.strip_prefix("xmlns:") {
                    p
                } else {
                    continue;
                };
                scopes
                    .uris
                    .entry(p.to_string())
                    .or_default()
                    .push(v.clone());
                scopes.decls.push(p.to_string());
            }
            let (ns, local) = resolve(&scopes, qname, false)?;
            let mut attrs = Vec::new();
            for (an, v) in raw {
                if an == "xmlns" || an.starts_with("xmlns:") {
                    continue;
                }
                let (ans, al) = resolve(&scopes, an, true)?;
                attrs.push((ans, al, v));
            }
            budget.take(size_of::<El>() + qname.len() * 2 + ns.len())?;
            let e = El {
                qname: qname.to_string(),
                ns,
                local,
                attrs,
                kids: Vec::new(),
                text: String::new(),
            };
            if empty {
                scopes.close();
                attach(e, &mut stack, &mut roots);
            } else {
                stack.push(e);
            }
        }
    }
    if !stack.is_empty() {
        return Err(Error::Corrupt);
    }
    Ok(roots)
}

fn attach(e: El, stack: &mut [El], roots: &mut Vec<El>) {
    match stack.last_mut() {
        Some(p) => p.kids.push(e),
        None => roots.push(e),
    }
}

fn name(s: &str) -> Result<(&str, &str), Error> {
    let end = s
        .find(|c: char| c.is_ascii_whitespace() || matches!(c, '/' | '>' | '=' | '<' | '"' | '\''))
        .unwrap_or(s.len());
    if end == 0 {
        return Err(Error::Corrupt);
    }
    Ok((&s[..end], &s[end..]))
}

/// The namespace declarations in scope: each prefix's URIs, innermost last, so a lookup costs
/// one hash whatever the number of declarations; `decls` lists the prefixes in declaration
/// order and `marks` where each open element's declarations start.
#[derive(Default)]
struct Scopes {
    uris: HashMap<String, Vec<String>>,
    decls: Vec<String>,
    marks: Vec<usize>,
}

impl Scopes {
    /// Ends the innermost element's declarations.
    fn close(&mut self) {
        let at = self.marks.pop().unwrap_or(0);
        for p in self.decls.drain(at..) {
            if let Some(v) = self.uris.get_mut(&p) {
                v.pop();
            }
        }
    }
}

fn resolve(scopes: &Scopes, qname: &str, attr: bool) -> Result<(String, String), Error> {
    let (prefix, local) = match qname.split_once(':') {
        Some((p, l)) => (p, l),
        None if attr => return Ok((String::new(), qname.to_string())),
        None => ("", qname),
    };
    if local.is_empty() || local.contains(':') {
        return Err(Error::Corrupt);
    }
    let ns = if prefix == "xml" {
        XML.to_string()
    } else {
        match scopes.uris.get(prefix).and_then(|v| v.last()) {
            Some(u) => u.clone(),
            None if prefix.is_empty() => String::new(),
            None => return Err(Error::Corrupt),
        }
    };
    Ok((ns, local.to_string()))
}

fn unescape(s: &str, out: &mut String, budget: &mut Budget) -> Result<(), Error> {
    budget.take(s.len())?;
    out.try_reserve(s.len()).map_err(|_| Error::TooBig)?;
    let mut rest = s;
    while let Some(a) = rest.find('&') {
        out.push_str(&rest[..a]);
        let r = &rest[a + 1..];
        let end = r.find(';').filter(|&e| e <= 10).ok_or(Error::Corrupt)?;
        let c = match &r[..end] {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "quot" => '"',
            "apos" => '\'',
            e => {
                let n = if let Some(h) = e.strip_prefix("#x") {
                    u32::from_str_radix(h, 16).ok()
                } else if let Some(d) = e.strip_prefix('#') {
                    d.parse().ok()
                } else {
                    None
                };
                n.and_then(char::from_u32)
                    .filter(|&c| c != '\0')
                    .ok_or(Error::Corrupt)?
            }
        };
        out.push(c);
        rest = &r[end + 1..];
    }
    out.push_str(rest);
    Ok(())
}
