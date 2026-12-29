//! D3DPreprocess: a C99 preprocessor as fxc runs it before HLSL or shader assembly.
//!
//! Object-like and function-like macros (`#`, `##`, `...`/`__VA_ARGS__`, arguments across
//! lines), `#if`/`#elif` integer expressions with `defined`, `#ifdef`, `#ifndef`, `#else`,
//! `#endif`, `#undef`, `#error`, `#line`, `#pragma once` (other pragmas pass through to the
//! output), `__LINE__`/`__FILE__`, and `#include` through the app's ID3DInclude or
//! D3D_COMPILE_STANDARD_FILE_INCLUDE (which resolves every include from the first file's
//! directory, as Windows does; hlsl_d3d9.c `test_include`).
//!
//! Expansion follows Prosser's hide-set algorithm: every token carries the names of the
//! macros it came out of, and a name in its own hide set is not expanded again.
//! The output is the expanded text with `#line` markers wherever the line numbering of the
//! output stops matching the source (file entry and return, skipped groups); messages are
//! `file(line): error: text`, the file empty when the caller passed no source name.

use core::ffi::{c_char, c_void};
use core::hash::{BuildHasherDefault, Hash, Hasher};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Token text: up to 22 bytes inline (no allocation per token), longer ones shared.
#[derive(Clone)]
enum Text {
    Inline(u8, [u8; 22]),
    Heap(Rc<[u8]>),
}

impl core::ops::Deref for Text {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Text::Inline(n, b) => &b[..usize::from(*n)],
            Text::Heap(r) => r,
        }
    }
}

impl From<&[u8]> for Text {
    fn from(s: &[u8]) -> Self {
        match u8::try_from(s.len()) {
            Ok(n) if n <= 22 => {
                let mut b = [0; 22];
                b[..s.len()].copy_from_slice(s);
                Text::Inline(n, b)
            }
            _ => Text::Heap(s.into()),
        }
    }
}

impl PartialEq for Text {
    fn eq(&self, o: &Self) -> bool {
        **self == **o
    }
}

impl Eq for Text {}

impl Hash for Text {
    fn hash<H: Hasher>(&self, h: &mut H) {
        (**self).hash(h);
    }
}

impl core::borrow::Borrow<[u8]> for Text {
    fn borrow(&self) -> &[u8] {
        self
    }
}

impl core::fmt::Debug for Text {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(self))
    }
}

/// FNV-1a for the macro table (short keys; the source is the app's own shader).
struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Self {
        Fnv(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, b: &[u8]) {
        for &c in b {
            self.0 = (self.0 ^ u64::from(c)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Ident,
    Number,
    Str,
    Char,
    Punct,
    /// An empty argument next to `##` (C99 6.10.3.3); never reaches the output.
    Placemarker,
}

/// Puts `body` in front of the pending `input` (a reversed stack). When nothing else is
/// pending the body's own buffer becomes the stack, so a large expansion is not copied; `out`
/// gets room for it once instead of growing by doubling (reduces peak memory).
fn push_front(input: &mut Vec<Tok>, out: &mut Vec<Tok>, mut body: Vec<Tok>) {
    let _ = out.try_reserve(body.len());
    if input.is_empty() {
        body.reverse();
        *input = body;
    } else {
        input.extend(body.into_iter().rev());
    }
}

/// A hide set: the ids of the macros a token was produced by, sorted, shared between tokens
/// (None: empty). Unions are linear merges charged to the expansion budget.
type HideSet = Option<Rc<[u32]>>;

fn hidden(h: &HideSet, id: u32) -> bool {
    h.as_ref().is_some_and(|s| s.binary_search(&id).is_ok())
}

#[derive(Clone, Debug)]
struct Tok {
    kind: Kind,
    text: Text,
    /// Whitespace before the token.
    space: bool,
    hide: HideSet,
}

impl Tok {
    fn new(kind: Kind, text: &[u8], space: bool) -> Self {
        Self {
            kind,
            text: text.into(),
            space,
            hide: None,
        }
    }
    fn is(&self, p: &[u8]) -> bool {
        self.kind == Kind::Punct && *self.text == *p
    }
}

/// One logical line: its tokens and the physical line it starts on (1-based).
struct Line {
    no: u32,
    toks: Vec<Tok>,
}

impl Line {
    fn directive(&self) -> bool {
        self.toks.first().is_some_and(|t| t.is(b"#"))
    }
}

const PUNCT3: [&[u8]; 3] = [b"<<=", b">>=", b"..."];
const PUNCT2: [&[u8]; 20] = [
    b"##", b"==", b"!=", b"<=", b">=", b"&&", b"||", b"<<", b">>", b"++", b"--", b"->", b"+=",
    b"-=", b"*=", b"/=", b"%=", b"&=", b"|=", b"^=",
];

fn ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

/// Splits `src` into logical lines of tokens: line splices removed, comments replaced by a
/// space (a block comment across lines keeps them one logical line, as C requires).
fn lex(src: &[u8]) -> Vec<Line> {
    // phase 2: line splices (and CRs before LF) removed; §splices§ holds the positions in
    // §s§ where a physical line ended inside a logical one
    let mut splices = Vec::new();
    let s: std::borrow::Cow<'_, [u8]> = if src.contains(&b'\\') || src.contains(&b'\r') {
        let mut chars = Vec::with_capacity(src.len());
        let mut i = 0;
        while i < src.len() {
            let c = src[i];
            if c == b'\\' {
                let n = match src.get(i + 1..) {
                    Some([b'\n', ..]) => 2,
                    Some([b'\r', b'\n', ..]) => 3,
                    _ => 0,
                };
                if n > 0 {
                    i += n;
                    splices.push(chars.len());
                    continue;
                }
            }
            if !(c == b'\r' && src.get(i + 1) == Some(&b'\n')) {
                chars.push(c);
            }
            i += 1;
        }
        chars.into()
    } else {
        src.into()
    };
    let s = &s[..];
    let (mut no, mut counted, mut spliced) = (1u32, 0usize, 0usize);
    let mut out: Vec<Line> = Vec::new();
    let mut cur: Option<Line> = None;
    let mut space = false;
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if c == b'\n' {
            out.extend(cur.take());
            space = false;
            i += 1;
            continue;
        }
        if matches!(c, b' ' | b'\t' | b'\r' | 0x0b | 0x0c) {
            space = true;
            i += 1;
            continue;
        }
        if c == b'/' && s.get(i + 1) == Some(&b'/') {
            while i < s.len() && s[i] != b'\n' {
                i += 1;
            }
            space = true;
            continue;
        }
        if c == b'/' && s.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < s.len() && !(s[i] == b'*' && s.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            i = (i + 2).min(s.len());
            space = true;
            continue;
        }
        let start = i;
        let kind = if ident_char(c) && !c.is_ascii_digit() {
            while i < s.len() && ident_char(s[i]) {
                i += 1;
            }
            Kind::Ident
        } else if c.is_ascii_digit() || (c == b'.' && s.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            i += 1;
            while i < s.len() {
                let d = s[i];
                let sign =
                    matches!(d, b'+' | b'-') && matches!(s[i - 1], b'e' | b'E' | b'p' | b'P');
                if !(sign || ident_char(d) || d == b'.') {
                    break;
                }
                i += 1;
            }
            Kind::Number
        } else if c == b'"' || c == b'\'' {
            let mut j = i + 1;
            while j < s.len() && s[j] != c && s[j] != b'\n' {
                j += if s[j] == b'\\' && s.get(j + 1).is_some_and(|&n| n != b'\n') {
                    2
                } else {
                    1
                };
            }
            if j < s.len() && s[j] == c {
                i = j + 1;
                if c == b'"' { Kind::Str } else { Kind::Char }
            } else {
                // an unmatched quote (shader assembly comments: asm.c quotation_marks_test)
                i += 1;
                Kind::Punct
            }
        } else {
            let rest = &s[i..];
            i += match rest.get(1) {
                Some(n) if b"#=&|<>+-.".contains(n) => {
                    if PUNCT3.iter().any(|p| rest.starts_with(p)) {
                        3
                    } else if PUNCT2.iter().any(|p| rest.starts_with(p)) {
                        2
                    } else {
                        1
                    }
                }
                _ => 1,
            };
            Kind::Punct
        };
        let line = cur.get_or_insert_with(|| {
            no += s[counted..start].iter().filter(|&&c| c == b'\n').count() as u32;
            counted = start;
            while splices.get(spliced).is_some_and(|&p| p <= start) {
                no += 1;
                spliced += 1;
            }
            Line {
                no,
                toks: Vec::with_capacity(16),
            }
        });
        let first = line.toks.is_empty();
        line.toks
            .push(Tok::new(kind, &s[start..i], space && !first));
        space = false;
    }
    out.extend(cur);
    out
}

/// A token sequence as one string (`#include <...>`, `#error`, `#pragma`).
fn spell(toks: &[Tok]) -> Vec<u8> {
    let mut v = Vec::new();
    for (k, t) in toks.iter().enumerate() {
        if k > 0 && t.space {
            v.push(b' ');
        }
        v.extend_from_slice(&t.text);
    }
    v
}

struct Macro {
    /// None: object-like.
    params: Option<Vec<Text>>,
    variadic: bool,
    body: Vec<Tok>,
}

impl Macro {
    fn same(&self, o: &Macro) -> bool {
        self.params == o.params
            && self.variadic == o.variadic
            && self.body.len() == o.body.len()
            && self
                .body
                .iter()
                .zip(&o.body)
                .all(|(a, b)| a.text == b.text && a.space == b.space)
    }
}

/// Where `#include` files come from.
pub trait Includer {
    /// Opens `name` (`system`: written `<name>`) for the file whose open token is `parent`
    /// (0: the main source); returns the file's bytes and its own token.
    fn open(&mut self, system: bool, name: &[u8], parent: usize) -> Option<(Vec<u8>, usize)>;
    /// Releases a file `open` returned.
    fn close(&mut self, token: usize);
    /// A key for `#pragma once`.
    fn key(&self, name: &[u8]) -> Vec<u8> {
        name.to_vec()
    }
}

/// No include handler: every `#include` fails.
pub struct NoIncludes;

impl Includer for NoIncludes {
    fn open(&mut self, _: bool, _: &[u8], _: usize) -> Option<(Vec<u8>, usize)> {
        None
    }
    fn close(&mut self, _: usize) {}
}

/// D3D_COMPILE_STANDARD_FILE_INCLUDE: files relative to the main source's directory (the
/// current directory when the source has no name).
pub struct FileIncludes {
    pub base: std::path::PathBuf,
}

impl FileIncludes {
    fn path(&self, name: &[u8]) -> std::path::PathBuf {
        let n = std::path::PathBuf::from(String::from_utf8_lossy(name).into_owned());
        if n.is_absolute() {
            n
        } else {
            self.base.join(n)
        }
    }
}

impl Includer for FileIncludes {
    fn open(&mut self, _: bool, name: &[u8], _: usize) -> Option<(Vec<u8>, usize)> {
        std::fs::read(self.path(name)).ok().map(|v| (v, 0))
    }
    fn close(&mut self, _: usize) {}
    fn key(&self, name: &[u8]) -> Vec<u8> {
        self.path(name).to_string_lossy().into_owned().into_bytes()
    }
}

/// What D3DPreprocess produces.
#[derive(Debug, Default)]
pub struct Output {
    pub text: Vec<u8>,
    pub messages: Vec<u8>,
    pub failed: bool,
    /// One of the size bounds stopped it (expansion budget, include count, output size):
    /// D3DPreprocess then hands the call to Wine's copy rather than refuse a legitimate but
    /// very large shader.
    pub too_large: bool,
}

const MAX_INCLUDE_DEPTH: u32 = 64;
/// Bounds on what one call may produce: files opened, macro tokens substituted, output bytes
/// (exponential includes or macros fail with an error instead of exhausting memory).
const MAX_INCLUDES: u32 = 10_000;
const MAX_EXPANSION: usize = 1 << 20;
const MAX_OUTPUT: usize = 1 << 28;

struct Cond {
    /// The enclosing groups are all active.
    outer: bool,
    /// This group's lines are emitted.
    active: bool,
    /// A branch of this `#if` was taken.
    taken: bool,
    seen_else: bool,
}

struct Pp<'a> {
    macros: HashMap<Text, Rc<Macro>, BuildHasherDefault<Fnv>>,
    /// Hide-set ids of the macro names expanded so far.
    ids: HashMap<Text, u32, BuildHasherDefault<Fnv>>,
    inc: &'a mut dyn Includer,
    out: Output,
    once: HashSet<Vec<u8>>,
    depth: u32,
    /// Files opened so far, macro tokens substituted so far.
    includes: u32,
    expanded: usize,
    /// Depth of argument pre-expansion (it recurses).
    nest: u32,
    /// Argument tokens held by the enclosing pre-expansions: every level keeps its own copy,
    /// so deep nesting of a long argument costs depth × length (DC1: 256 levels of a
    /// 200k-token argument took more than 5.8 GB).
    held: usize,
    file: Rc<[u8]>,
    file_key: Vec<u8>,
    /// Reported line = physical line + delta (`#line`).
    delta: i64,
    line: u32,
    /// The reported line the next output line has; None: a `#line` marker comes first.
    out_line: Option<i64>,
}

/// Preprocesses `src` (the main file `name`, empty when unnamed) with `defines` (name, value)
/// predefined.
pub fn preprocess(
    src: &[u8],
    name: &[u8],
    defines: &[(Vec<u8>, Vec<u8>)],
    inc: &mut dyn Includer,
) -> Output {
    let mut pp = Pp {
        macros: HashMap::default(),
        ids: HashMap::default(),
        inc,
        out: Output::default(),
        once: HashSet::new(),
        depth: 0,
        includes: 0,
        expanded: 0,
        nest: 0,
        held: 0,
        file: name.into(),
        file_key: name.to_vec(),
        delta: 0,
        line: 0,
        out_line: None,
    };
    for (n, v) in defines {
        let mut l = n.clone();
        l.push(b' ');
        l.extend_from_slice(v);
        if let Some(line) = lex(&l).into_iter().next() {
            pp.define(&line.toks);
        }
    }
    pp.run(src, 0);
    pp.out
}

impl Pp<'_> {
    fn message(&mut self, kind: &str, msg: &[u8]) {
        let m = &mut self.out.messages;
        m.extend_from_slice(&self.file);
        m.extend_from_slice(
            format!("({}): {kind}: ", i64::from(self.line) + self.delta).as_bytes(),
        );
        m.extend_from_slice(msg);
        m.push(b'\n');
    }

    fn error(&mut self, msg: &[u8]) {
        self.out.failed = true;
        self.message("error", msg);
    }

    fn quoted(name: &[u8]) -> Vec<u8> {
        let mut v = vec![b'"'];
        for &c in name {
            if c == b'"' || c == b'\\' {
                v.push(b'\\');
            }
            v.push(c);
        }
        v.push(b'"');
        v
    }

    /// Writes one output line of tokens for source line `self.line`.
    fn emit_toks(&mut self, toks: &[Tok]) {
        self.sync();
        let v = &mut self.out.text;
        let mut prev: Option<&Tok> = None;
        for t in toks.iter().filter(|t| t.kind != Kind::Placemarker) {
            if let Some(p) = prev
                && (t.space || glue(p, t))
            {
                v.push(b' ');
            }
            v.extend_from_slice(&t.text);
            prev = Some(t);
        }
        v.push(b'\n');
        self.out_line = Some(i64::from(self.line) + self.delta + 1);
    }

    /// Writes one output line for source line `self.line`.
    fn emit(&mut self, text: &[u8]) {
        self.sync();
        self.out.text.extend_from_slice(text);
        self.out.text.push(b'\n');
        self.out_line = Some(i64::from(self.line) + self.delta + 1);
    }

    /// Brings the output to source line `self.line`: newlines or a `#line` marker.
    fn sync(&mut self) {
        let want = i64::from(self.line) + self.delta;
        match self.out_line {
            Some(n) if n == want => {}
            Some(n) if n < want && want - n <= 8 => {
                for _ in n..want {
                    self.out.text.push(b'\n');
                }
            }
            _ => {
                let q = Self::quoted(&self.file);
                let t = &mut self.out.text;
                t.extend_from_slice(format!("#line {want} ").as_bytes());
                t.extend_from_slice(&q);
                t.push(b'\n');
            }
        }
    }

    /// Runs one file (`token`: its include token, the parent of its own includes).
    fn run(&mut self, src: &[u8], token: usize) {
        let end = src.iter().position(|&c| c == 0).unwrap_or(src.len());
        let lines = lex(&src[..end]);
        let mut conds: Vec<Cond> = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let l = &lines[i];
            i += 1;
            self.line = l.no;
            if self.out.text.len() > MAX_OUTPUT || self.expanded == usize::MAX {
                if self.expanded != usize::MAX {
                    self.error(b"preprocessed output too large");
                    self.out.too_large = true;
                    self.expanded = usize::MAX;
                }
                return;
            }
            let active = conds.last().is_none_or(|c| c.active);
            if !l.directive() {
                if active
                    && !l.toks.iter().any(|t| {
                        t.kind == Kind::Ident
                            && (self.macros.contains_key(&*t.text)
                                || matches!(&*t.text, b"__LINE__" | b"__FILE__"))
                    })
                {
                    self.emit_toks(&l.toks);
                } else if active {
                    let mut more = |pp: &mut Self| -> Option<Vec<Tok>> {
                        let n = lines.get(i)?;
                        if n.directive() {
                            return None;
                        }
                        i += 1;
                        pp.line = n.no;
                        Some(n.toks.clone())
                    };
                    let toks = self.expand(l.toks.clone(), &mut more);
                    let last = self.line;
                    self.line = l.no;
                    self.emit_toks(&toks);
                    if last != l.no {
                        self.line = last;
                        self.out_line = None;
                    }
                }
                continue;
            }
            let Some(d) = l.toks.get(1) else { continue };
            let rest = &l.toks[2.min(l.toks.len())..];
            let dname: &[u8] = if d.kind == Kind::Ident { &d.text } else { b"" };
            match dname {
                b"if" | b"ifdef" | b"ifndef" => {
                    let take = active && self.condition(dname, rest);
                    conds.push(Cond {
                        outer: active,
                        active: take,
                        taken: take,
                        seen_else: false,
                    });
                }
                b"elif" => {
                    let Some(c) = conds.last() else {
                        self.error(b"#elif without #if");
                        continue;
                    };
                    if c.seen_else {
                        self.error(b"#elif after #else");
                        continue;
                    }
                    let (outer, taken) = (c.outer, c.taken);
                    let take = outer && !taken && self.condition(b"if", rest);
                    if let Some(c) = conds.last_mut() {
                        c.active = take;
                        c.taken |= take;
                    }
                }
                b"else" => match conds.last_mut() {
                    Some(c) if !c.seen_else => {
                        c.active = c.outer && !c.taken;
                        c.taken = true;
                        c.seen_else = true;
                    }
                    Some(_) => self.error(b"#else after #else"),
                    None => self.error(b"#else without #if"),
                },
                b"endif" => {
                    if conds.pop().is_none() {
                        self.error(b"#endif without #if");
                    }
                }
                _ if !active => {}
                b"define" => self.define(rest),
                b"undef" => match rest.first() {
                    Some(t) if t.kind == Kind::Ident => {
                        self.macros.remove(&t.text);
                    }
                    _ => self.error(b"#undef expects a macro name"),
                },
                b"include" => self.include(rest, token),
                b"error" => {
                    let mut m = b"#error ".to_vec();
                    m.extend(spell(rest));
                    self.error(&m);
                }
                b"pragma" => {
                    if rest.len() == 1 && *rest[0].text == *b"once" {
                        self.once.insert(self.file_key.clone());
                    } else {
                        let mut m = b"#pragma ".to_vec();
                        m.extend(spell(rest));
                        self.emit(&m);
                    }
                }
                b"line" => self.line_directive(rest),
                b"" if d.kind == Kind::Number => self.line_directive(&l.toks[1..]),
                _ => {
                    let mut m = b"invalid preprocessor command '".to_vec();
                    m.extend_from_slice(&d.text);
                    m.push(b'\'');
                    self.error(&m);
                }
            }
        }
        if !conds.is_empty() {
            self.error(b"unexpected end of file in a conditional (#if without #endif)");
        }
    }

    fn line_directive(&mut self, rest: &[Tok]) {
        let toks = self.expand(rest.to_vec(), &mut |_| None);
        let n = toks
            .first()
            .filter(|t| t.kind == Kind::Number)
            .and_then(|t| std::str::from_utf8(&t.text).ok()?.parse::<i64>().ok());
        let Some(n) = n else {
            self.error(b"#line expects a line number");
            return;
        };
        // C99 6.10.4: 1..=2147483647 (keeps the reported-line arithmetic in range)
        if !(1..=2_147_483_647).contains(&n) {
            self.error(b"#line number out of range");
            return;
        }
        if let Some(f) = toks.get(1).filter(|t| t.kind == Kind::Str) {
            self.file = f.text[1..f.text.len() - 1].into();
        }
        // the next physical line is reported as n
        self.delta = n - i64::from(self.line) - 1;
        self.out_line = None;
    }

    fn define(&mut self, toks: &[Tok]) {
        let Some(name) = toks.first().filter(|t| t.kind == Kind::Ident) else {
            self.error(b"#define expects a macro name");
            return;
        };
        if *name.text == *b"defined" {
            self.error(b"'defined' cannot be a macro name");
            return;
        }
        let mut k = 1;
        let mut params = None;
        let mut variadic = false;
        if toks.get(1).is_some_and(|t| t.is(b"(") && !t.space) {
            let mut ps: Vec<Text> = Vec::new();
            k = 2;
            let mut ok = false;
            while let Some(t) = toks.get(k) {
                k += 1;
                if t.is(b")") && ps.is_empty() {
                    ok = true;
                    break;
                }
                if t.is(b"...") {
                    variadic = true;
                    ps.push(b"__VA_ARGS__".as_slice().into());
                } else if t.kind == Kind::Ident {
                    ps.push(t.text.clone());
                    if toks.get(k).is_some_and(|n| n.is(b"...")) {
                        variadic = true;
                        k += 1;
                    }
                } else {
                    break;
                }
                match toks.get(k) {
                    Some(t) if t.is(b")") => {
                        k += 1;
                        ok = true;
                        break;
                    }
                    Some(t) if t.is(b",") && !variadic => k += 1,
                    _ => break,
                }
            }
            if !ok {
                self.error(b"invalid macro parameter list");
                return;
            }
            params = Some(ps);
        }
        let mut body = toks[k.min(toks.len())..].to_vec();
        if let Some(f) = body.first_mut() {
            f.space = false;
        }
        if body.first().is_some_and(|t| t.is(b"##")) || body.last().is_some_and(|t| t.is(b"##")) {
            self.error(b"'##' cannot appear at either end of a macro expansion");
            return;
        }
        let m = Macro {
            params,
            variadic,
            body,
        };
        if let Some(old) = self.macros.get(&name.text)
            && !old.same(&m)
        {
            let mut msg = b"macro redefinition: ".to_vec();
            msg.extend_from_slice(&name.text);
            self.message("warning", &msg);
        }
        self.macros.insert(name.text.clone(), Rc::new(m));
    }

    fn condition(&mut self, kind: &[u8], rest: &[Tok]) -> bool {
        if kind != b"if" {
            let Some(t) = rest.first().filter(|t| t.kind == Kind::Ident) else {
                self.error(b"#ifdef/#ifndef expects a macro name");
                return false;
            };
            return self.macros.contains_key(&t.text) == (kind == b"ifdef");
        }
        // `defined X` and `defined(X)` before expansion
        let mut v = Vec::with_capacity(rest.len());
        let mut k = 0;
        while k < rest.len() {
            let t = &rest[k];
            if t.kind == Kind::Ident && *t.text == *b"defined" {
                let (name, n) = match (rest.get(k + 1), rest.get(k + 2), rest.get(k + 3)) {
                    (Some(p), Some(x), Some(c)) if p.is(b"(") && c.is(b")") => (Some(x), 4),
                    (Some(x), ..) if x.kind == Kind::Ident => (Some(x), 2),
                    _ => (None, 1),
                };
                let Some(name) = name.filter(|x| x.kind == Kind::Ident) else {
                    self.error(b"'defined' expects a macro name");
                    return false;
                };
                let d = self.macros.contains_key(&name.text);
                v.push(Tok::new(Kind::Number, if d { b"1" } else { b"0" }, t.space));
                k += n;
            } else {
                v.push(t.clone());
                k += 1;
            }
        }
        let toks = self.expand(v, &mut |_| None);
        let mut e = Expr {
            toks: &toks,
            pos: 0,
            err: None,
            depth: 0,
        };
        let r = e.ternary(true);
        if toks.is_empty() {
            e.err = Some("#if with no expression");
        } else if e.err.is_none() && e.pos < toks.len() {
            e.err = Some("unexpected tokens after the #if expression");
        }
        if let Some(m) = e.err {
            self.error(m.as_bytes());
            return false;
        }
        r != 0
    }

    fn include(&mut self, rest: &[Tok], parent: usize) {
        let toks = if rest
            .first()
            .is_some_and(|t| t.kind == Kind::Str || t.is(b"<"))
        {
            rest.to_vec()
        } else {
            self.expand(rest.to_vec(), &mut |_| None)
        };
        let (system, name) = match toks.first() {
            Some(t) if t.kind == Kind::Str => (false, t.text[1..t.text.len() - 1].to_vec()),
            Some(t) if t.is(b"<") => match toks.iter().position(|t| t.is(b">")) {
                Some(e) => (true, spell(&toks[1..e])),
                None => {
                    self.error(b"#include expects \"file\" or <file>");
                    return;
                }
            },
            _ => {
                self.error(b"#include expects \"file\" or <file>");
                return;
            }
        };
        let key = self.inc.key(&name);
        if self.once.contains(&key) {
            return;
        }
        if self.depth >= MAX_INCLUDE_DEPTH {
            self.error(b"#include nested too deeply");
            return;
        }
        if self.includes >= MAX_INCLUDES || self.out.text.len() > MAX_OUTPUT {
            self.error(b"too many #include files");
            self.out.too_large = true;
            return;
        }
        self.includes += 1;
        let Some((data, token)) = self.inc.open(system, &name, parent) else {
            let mut m = b"failed to open source file: '".to_vec();
            m.extend_from_slice(&name);
            m.push(b'\'');
            self.error(&m);
            return;
        };
        let saved = (
            core::mem::replace(&mut self.file, name.as_slice().into()),
            core::mem::replace(&mut self.file_key, key),
            core::mem::replace(&mut self.delta, 0),
            self.line,
        );
        self.depth += 1;
        self.out_line = None;
        self.run(&data, token);
        self.depth -= 1;
        self.inc.close(token);
        (self.file, self.file_key, self.delta, self.line) = saved;
        self.out_line = None;
    }

    /// The expansion budget is spent (reported once): every caller stops at once.
    fn exhausted(&mut self) -> bool {
        if self.expanded <= MAX_EXPANSION {
            return false;
        }
        if self.expanded != usize::MAX {
            self.error(b"macro expansion too large");
            self.out.too_large = true;
            self.expanded = usize::MAX;
        }
        true
    }

    /// Adds `hide` to every token's hide set: one union per distinct input set (tokens that
    /// share a set share the result), the budget checked before each. False when
    /// the budget ran out.
    fn add_hide_all(&mut self, body: &mut [Tok], hide: &HideSet) -> bool {
        let mut memo: HashMap<usize, HideSet, BuildHasherDefault<Fnv>> = HashMap::default();
        for b in body.iter_mut() {
            // every input set is alive (held by a token of `body`), so its address is unique
            let key = b
                .hide
                .as_ref()
                .map_or(0, |s| Rc::as_ptr(s).cast::<u32>() as usize);
            if let Some(r) = memo.get(&key) {
                b.hide = r.clone();
                continue;
            }
            if self.exhausted() {
                return false;
            }
            let r = self.union(&b.hide, hide);
            memo.insert(key, r.clone());
            b.hide = r;
        }
        !self.exhausted()
    }

    /// `a` ∪ `b` (a sorted merge), its work charged to the expansion budget.
    fn union(&mut self, a: &HideSet, b: &HideSet) -> HideSet {
        let (x, y) = match (a, b) {
            (None, _) => return b.clone(),
            (_, None) => return a.clone(),
            (Some(x), Some(y)) if Rc::ptr_eq(x, y) => return a.clone(),
            (Some(x), Some(y)) => (x, y),
        };
        self.expanded = self.expanded.saturating_add(x.len() + y.len());
        let mut v = Vec::with_capacity(x.len() + y.len());
        let (mut i, mut j) = (0, 0);
        while i < x.len() && j < y.len() {
            let (p, q) = (x[i], y[j]);
            v.push(p.min(q));
            i += usize::from(p <= q);
            j += usize::from(q <= p);
        }
        v.extend_from_slice(&x[i..]);
        v.extend_from_slice(&y[j..]);
        Some(v.into())
    }

    /// Macro-expands `toks`; `more` supplies the following lines when a function-like
    /// macro's arguments continue past the end of the line.
    fn expand(
        &mut self,
        toks: Vec<Tok>,
        more: &mut dyn FnMut(&mut Self) -> Option<Vec<Tok>>,
    ) -> Vec<Tok> {
        let mut input = toks;
        input.reverse();
        let mut out = Vec::with_capacity(input.len());
        while let Some(t) = input.pop() {
            if self.exhausted() {
                return out;
            }
            if t.kind != Kind::Ident
                || self
                    .ids
                    .get(&*t.text)
                    .is_some_and(|&id| hidden(&t.hide, id))
            {
                out.push(t);
                continue;
            }
            let Some(m) = self.macros.get(&t.text).cloned() else {
                match &*t.text {
                    b"__LINE__" => {
                        let n = (i64::from(self.line) + self.delta).to_string();
                        out.push(Tok::new(Kind::Number, n.as_bytes(), t.space));
                    }
                    b"__FILE__" => {
                        let q = Self::quoted(&self.file);
                        out.push(Tok::new(Kind::Str, &q, t.space));
                    }
                    _ => out.push(t),
                }
                continue;
            };
            // the invocation's hide set plus the macro's own name, shared by the result
            let id = match self.ids.get(&*t.text) {
                Some(&id) => id,
                None => {
                    let id = u32::try_from(self.ids.len()).unwrap_or(u32::MAX);
                    self.ids.insert(t.text.clone(), id);
                    id
                }
            };
            let hide = self.union(&t.hide, &Some(Rc::from([id].as_slice())));
            let Some(params) = &m.params else {
                let mut body = self.substitute(&m, &[], &[]);
                if !self.add_hide_all(&mut body, &hide) {
                    return out;
                }
                if let Some(f) = body.first_mut() {
                    f.space = t.space;
                }
                self.expanded = self.expanded.saturating_add(body.len());
                if self.exhausted() {
                    return out;
                }
                push_front(&mut input, &mut out, body);
                continue;
            };
            while input.is_empty() {
                let Some(l) = more(self) else { break };
                input.extend(l.into_iter().rev());
            }
            if !input.last().is_some_and(|n| n.is(b"(")) {
                out.push(t);
                continue;
            }
            input.pop();
            let mut args: Vec<Vec<Tok>> = Vec::new();
            let mut cur = Vec::new();
            let mut depth = 0u32;
            let mut closed = false;
            loop {
                let a = match input.pop() {
                    Some(a) => a,
                    None => match more(self) {
                        Some(l) => {
                            input.extend(l.into_iter().rev());
                            if let Some(f) = input.last_mut() {
                                f.space = true;
                            }
                            continue;
                        }
                        None => break,
                    },
                };
                if a.is(b"(") {
                    depth += 1;
                } else if a.is(b")") {
                    if depth == 0 {
                        args.push(core::mem::take(&mut cur));
                        closed = true;
                        break;
                    }
                    depth -= 1;
                } else if a.is(b",") && depth == 0 && (!m.variadic || args.len() + 1 < params.len())
                {
                    args.push(core::mem::take(&mut cur));
                    continue;
                }
                cur.push(a);
            }
            if !closed {
                let mut msg = b"unterminated argument list invoking macro '".to_vec();
                msg.extend_from_slice(&t.text);
                msg.push(b'\'');
                self.error(&msg);
                out.push(t);
                continue;
            }
            if params.is_empty() && args.len() == 1 && args[0].is_empty() {
                args.clear();
            }
            if m.variadic && args.len() + 1 == params.len() {
                args.push(Vec::new());
            }
            if args.len() != params.len() {
                let mut msg = b"wrong number of arguments to macro '".to_vec();
                msg.extend_from_slice(&t.text);
                msg.push(b'\'');
                self.error(&msg);
                continue;
            }
            let mut body = self.substitute(&m, params, &args);
            if !self.add_hide_all(&mut body, &hide) {
                return out;
            }
            if let Some(f) = body.first_mut() {
                f.space = t.space;
            }
            self.expanded = self.expanded.saturating_add(body.len());
            if self.exhausted() {
                return out;
            }
            push_front(&mut input, &mut out, body);
        }
        out
    }

    fn substitute(&mut self, m: &Macro, params: &[Text], args: &[Vec<Tok>]) -> Vec<Tok> {
        let param = |t: &Tok| {
            (t.kind == Kind::Ident)
                .then(|| params.iter().position(|p| **p == *t.text))
                .flatten()
        };
        let body = &m.body;
        let mut res: Vec<Tok> = Vec::new();
        // each argument is fully macro-expanded once, then used at every occurrence of its
        // parameter (C99 6.10.3.1; re-expanding per occurrence was exponential)
        let mut expanded_args: Vec<Option<Vec<Tok>>> = vec![None; args.len()];
        let mut paste = false;
        let mut k = 0;
        while k < body.len() {
            let t = &body[k];
            k += 1;
            if t.is(b"##") {
                paste = true;
                continue;
            }
            if !paste && !t.is(b"#") && param(t).is_none() {
                res.push(t.clone());
                continue;
            }
            let mut new: Vec<Tok> = match (t.is(b"#"), body.get(k).and_then(param)) {
                (true, Some(p)) => {
                    k += 1;
                    vec![Tok::new(Kind::Str, &stringize(&args[p]), t.space)]
                }
                _ => match param(t) {
                    Some(p) => {
                        let raw = paste || body.get(k).is_some_and(|n| n.is(b"##"));
                        if !raw && expanded_args[p].is_none() {
                            let held = self.held.saturating_add(args[p].len());
                            if held > MAX_EXPANSION {
                                self.error(b"macro arguments nested too deeply");
                                self.out.too_large = true;
                                self.expanded = usize::MAX;
                                return Vec::new();
                            }
                            let v = if self.nest >= MAX_NEST {
                                self.error(b"macro arguments nested too deeply");
                                args[p].clone()
                            } else {
                                self.nest += 1;
                                self.held = held;
                                let v = self.expand(args[p].clone(), &mut |_| None);
                                self.held -= args[p].len();
                                self.nest -= 1;
                                v
                            };
                            expanded_args[p] = Some(v);
                        }
                        let src = match &expanded_args[p] {
                            Some(v) if !raw => v,
                            _ => &args[p],
                        };
                        // the budget is checked before the copy is made
                        let total = self
                            .expanded
                            .saturating_add(res.len())
                            .saturating_add(src.len());
                        if total > MAX_EXPANSION || self.expanded > MAX_EXPANSION {
                            self.expanded = self.expanded.max(total);
                            self.exhausted();
                            return Vec::new();
                        }
                        let mut v = src.clone();
                        match v.first_mut() {
                            Some(f) => f.space = t.space,
                            None if raw => v.push(Tok::new(Kind::Placemarker, b"", t.space)),
                            None => {}
                        }
                        v
                    }
                    None => vec![t.clone()],
                },
            };
            if paste && !new.is_empty() {
                paste = false;
                let first = new.remove(0);
                match res.pop() {
                    Some(l) if l.kind == Kind::Placemarker => res.push(first),
                    Some(l) if first.kind == Kind::Placemarker => res.push(l),
                    Some(l) => {
                        let mut text = l.text.to_vec();
                        text.extend_from_slice(&first.text);
                        let mut toks = lex(&text)
                            .into_iter()
                            .next()
                            .map(|x| x.toks)
                            .unwrap_or_default();
                        if toks.len() != 1 {
                            let mut msg = b"pasting does not give a valid token: ".to_vec();
                            msg.extend_from_slice(&text);
                            self.message("warning", &msg);
                        }
                        if let Some(f) = toks.first_mut() {
                            f.space = l.space;
                        }
                        res.extend(toks);
                    }
                    None => res.push(first),
                }
            }
            res.extend(new);
        }
        res.retain(|t| t.kind != Kind::Placemarker);
        res
    }
}

fn stringize(toks: &[Tok]) -> Vec<u8> {
    let mut v = vec![b'"'];
    for (k, t) in toks.iter().enumerate() {
        if k > 0 && t.space {
            v.push(b' ');
        }
        for &c in t.text.iter() {
            if matches!(t.kind, Kind::Str | Kind::Char) && (c == b'"' || c == b'\\') {
                v.push(b'\\');
            }
            v.push(c);
        }
    }
    v.push(b'"');
    v
}

/// Two adjacent tokens, one of them out of a macro, that would read differently if written
/// without a space (source neighbours already lexed apart).
fn glue(a: &Tok, b: &Tok) -> bool {
    if a.hide.is_none() && b.hide.is_none() {
        return false;
    }
    let (Some(&x), Some(&y)) = (a.text.last(), b.text.first()) else {
        return false;
    };
    let word = |c: u8| ident_char(c) || c == b'.';
    (word(x) && word(y))
        || (x == b'/' && matches!(y, b'/' | b'*'))
        || (a.kind == Kind::Punct
            && b.kind == Kind::Punct
            && PUNCT2.iter().chain(&PUNCT3).any(|p| p[0] == x && p[1] == y))
}

/// An `#if` expression over expanded tokens (identifiers left over are 0).
struct Expr<'t> {
    toks: &'t [Tok],
    pos: usize,
    err: Option<&'static str>,
    /// Recursion depth (parentheses, unary operators, `?:`), bounded: the parser recurses.
    depth: u32,
}

const MAX_NEST: u32 = 256;

impl Expr<'_> {
    fn peek(&self, p: &[u8]) -> bool {
        self.toks.get(self.pos).is_some_and(|t| t.is(p))
    }

    fn fail(&mut self, m: &'static str) -> i64 {
        self.err.get_or_insert(m);
        0
    }

    /// `eval`: false inside a branch whose value is discarded (no division-by-zero error).
    fn ternary(&mut self, eval: bool) -> i64 {
        if self.depth >= MAX_NEST {
            return self.fail("#if expression nested too deeply");
        }
        self.depth += 1;
        let v = self.ternary_inner(eval);
        self.depth -= 1;
        v
    }

    fn ternary_inner(&mut self, eval: bool) -> i64 {
        let c = self.binary(0, eval);
        if !self.peek(b"?") {
            return c;
        }
        self.pos += 1;
        let a = self.ternary(eval && c != 0);
        if !self.peek(b":") {
            return self.fail("expected ':' in the #if expression");
        }
        self.pos += 1;
        let b = self.ternary(eval && c == 0);
        if c != 0 { a } else { b }
    }

    fn binary(&mut self, min: u8, eval: bool) -> i64 {
        const OPS: [(&[u8], u8); 18] = [
            (b"||", 1),
            (b"&&", 2),
            (b"|", 3),
            (b"^", 4),
            (b"&", 5),
            (b"==", 6),
            (b"!=", 6),
            (b"<", 7),
            (b">", 7),
            (b"<=", 7),
            (b">=", 7),
            (b"<<", 8),
            (b">>", 8),
            (b"+", 9),
            (b"-", 9),
            (b"*", 10),
            (b"/", 10),
            (b"%", 10),
        ];
        let mut l = self.unary(eval);
        while self.err.is_none() {
            let Some(t) = self.toks.get(self.pos) else {
                break;
            };
            let Some(&(op, prec)) = OPS.iter().find(|(o, _)| t.is(o)) else {
                break;
            };
            if prec <= min {
                break;
            }
            self.pos += 1;
            let ev = match op {
                b"||" => eval && l == 0,
                b"&&" => eval && l != 0,
                _ => eval,
            };
            let r = self.binary(prec, ev);
            l = match op {
                b"||" => i64::from(l != 0 || r != 0),
                b"&&" => i64::from(l != 0 && r != 0),
                b"|" => l | r,
                b"^" => l ^ r,
                b"&" => l & r,
                b"==" => i64::from(l == r),
                b"!=" => i64::from(l != r),
                b"<" => i64::from(l < r),
                b">" => i64::from(l > r),
                b"<=" => i64::from(l <= r),
                b">=" => i64::from(l >= r),
                b"<<" => l.wrapping_shl(r as u32),
                b">>" => l.wrapping_shr(r as u32),
                b"+" => l.wrapping_add(r),
                b"-" => l.wrapping_sub(r),
                b"*" => l.wrapping_mul(r),
                _ if r == 0 => {
                    if eval {
                        return self.fail("division by zero in the #if expression");
                    }
                    0
                }
                b"/" => l.wrapping_div(r),
                _ => l.wrapping_rem(r),
            };
        }
        l
    }

    fn unary(&mut self, eval: bool) -> i64 {
        if self.depth >= MAX_NEST {
            return self.fail("#if expression nested too deeply");
        }
        self.depth += 1;
        let v = self.unary_inner(eval);
        self.depth -= 1;
        v
    }

    fn unary_inner(&mut self, eval: bool) -> i64 {
        let Some(t) = self.toks.get(self.pos) else {
            return self.fail("unexpected end of the #if expression");
        };
        self.pos += 1;
        match t.kind {
            Kind::Number => match number(&t.text) {
                Some(v) => v,
                None => self.fail("invalid number in the #if expression"),
            },
            Kind::Char => char_value(&t.text),
            Kind::Ident => 0,
            _ if t.is(b"(") => {
                let v = self.ternary(eval);
                if !self.peek(b")") {
                    return self.fail("missing ')' in the #if expression");
                }
                self.pos += 1;
                v
            }
            _ if t.is(b"-") => self.unary(eval).wrapping_neg(),
            _ if t.is(b"+") => self.unary(eval),
            _ if t.is(b"~") => !self.unary(eval),
            _ if t.is(b"!") => i64::from(self.unary(eval) == 0),
            _ => self.fail("invalid token in the #if expression"),
        }
    }
}

fn number(t: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(t).ok()?;
    let s = s.trim_end_matches(['u', 'U', 'l', 'L']);
    let v = if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()?
    } else if s.len() > 1 && s.starts_with('0') {
        u64::from_str_radix(&s[1..], 8).ok()?
    } else {
        s.parse::<u64>().ok()?
    };
    Some(v as i64)
}

fn char_value(t: &[u8]) -> i64 {
    match t.get(1..t.len().saturating_sub(1)) {
        Some([b'\\', b'n']) => 10,
        Some([b'\\', b't']) => 9,
        Some([b'\\', b'0']) => 0,
        Some([b'\\', c] | [c]) => i64::from(*c),
        _ => 0,
    }
}

/// ID3DInclude's vtable (no IUnknown).
#[repr(C)]
struct IncludeVtbl {
    open: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const c_char,
        *const c_void,
        *mut *const c_void,
        *mut u32,
    ) -> i32,
    close: unsafe extern "system" fn(*mut c_void, *const c_void) -> i32,
}

/// An app's ID3DInclude; a file's token is the data pointer Open returned for it (the
/// parent_data of its own includes).
struct ComIncludes(*mut *const IncludeVtbl);

impl Includer for ComIncludes {
    fn open(&mut self, system: bool, name: &[u8], parent: usize) -> Option<(Vec<u8>, usize)> {
        let mut cname = name.to_vec();
        cname.push(0);
        let mut data: *const c_void = core::ptr::null();
        let mut bytes = 0u32;
        // SAFETY: the app's live ID3DInclude (D3DPreprocess' contract); the out pointers are
        // locals.
        let hr = unsafe {
            ((**self.0).open)(
                self.0.cast(),
                u32::from(system),
                cname.as_ptr().cast(),
                parent as *const c_void,
                &raw mut data,
                &raw mut bytes,
            )
        };
        if hr < 0 || (data.is_null() && bytes != 0) {
            return None;
        }
        let v = if data.is_null() {
            Vec::new()
        } else {
            // SAFETY: Open's contract: `data` holds `bytes` bytes until Close.
            unsafe { core::slice::from_raw_parts(data.cast::<u8>(), bytes as usize) }.to_vec()
        };
        Some((v, data as usize))
    }

    fn close(&mut self, token: usize) {
        // SAFETY: the app's live ID3DInclude; `token` is a pointer its Open returned.
        unsafe { ((**self.0).close)(self.0.cast(), token as *const c_void) };
    }
}

/// D3D_COMPILE_STANDARD_FILE_INCLUDE.
const STANDARD_FILE_INCLUDE: usize = 1;

/// D3DPreprocess' glue.
///
/// # Safety
/// D3DPreprocess' contract: `data` holds `size` bytes, `filename` is NULL or a C string,
/// `defines` NULL or an array of (name, definition) C-string pairs ending in a NULL name,
/// `include` NULL, D3D_COMPILE_STANDARD_FILE_INCLUDE or a live ID3DInclude, `out`/`errors`
/// NULL or writable.
pub unsafe fn export(
    data: *const c_void,
    size: usize,
    filename: *const c_char,
    defines: *const c_void,
    include: *mut c_void,
    out: *mut *mut c_void,
    errors: *mut *mut c_void,
) -> Option<i32> {
    use crate::com::{E_FAIL, E_INVALIDARG, S_OK};
    if !errors.is_null() {
        // SAFETY: writable by contract.
        unsafe { *errors = core::ptr::null_mut() };
    }
    if !out.is_null() {
        // SAFETY: writable by contract.
        unsafe { *out = core::ptr::null_mut() };
    }
    if data.is_null() || out.is_null() {
        return Some(E_INVALIDARG);
    }
    // SAFETY: `data` holds `size` bytes by contract.
    let src = unsafe { core::slice::from_raw_parts(data.cast::<u8>(), size) };
    let name = if filename.is_null() {
        Vec::new()
    } else {
        // SAFETY: a C string by contract.
        unsafe { core::ffi::CStr::from_ptr(filename) }
            .to_bytes()
            .to_vec()
    };
    let mut defs = Vec::new();
    let mut d = defines.cast::<[*const c_char; 2]>();
    while !d.is_null() {
        // SAFETY: a NULL-name-terminated array by contract.
        let [n, v] = unsafe { *d };
        if n.is_null() {
            break;
        }
        // SAFETY: a C string by contract.
        let n = unsafe { core::ffi::CStr::from_ptr(n) }.to_bytes().to_vec();
        let v = if v.is_null() {
            b"1".to_vec()
        } else {
            // SAFETY: a C string by contract.
            unsafe { core::ffi::CStr::from_ptr(v) }.to_bytes().to_vec()
        };
        defs.push((n, v));
        // SAFETY: the array's terminator is still ahead.
        d = unsafe { d.add(1) };
    }
    let r = match include as usize {
        0 => preprocess(src, &name, &defs, &mut NoIncludes),
        STANDARD_FILE_INCLUDE => {
            let p = std::path::PathBuf::from(String::from_utf8_lossy(&name).into_owned());
            let base = p
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_default();
            preprocess(src, &name, &defs, &mut FileIncludes { base })
        }
        _ => preprocess(src, &name, &defs, &mut ComIncludes(include.cast())),
    };
    let blob_of = |mut v: Vec<u8>| {
        v.push(0);
        crate::api::blob(&v)
    };
    if r.too_large {
        // past our bounds: Wine's preprocessor gets the call (it has no such bounds)
        return None;
    }
    if !r.messages.is_empty() && !errors.is_null() {
        match blob_of(r.messages) {
            // SAFETY: writable by contract.
            Ok(b) => unsafe { *errors = b.cast() },
            Err(hr) => return Some(hr),
        }
    }
    if r.failed {
        return Some(E_FAIL);
    }
    Some(match blob_of(r.text) {
        Ok(b) => {
            // SAFETY: checked non-null above.
            unsafe { *out = b.cast() };
            S_OK
        }
        Err(hr) => hr,
    })
}

#[cfg(test)]
mod tests;
