//! Registering vmmate's runtime and COM classes in a stopped environment's `system.reg` text
//! (docs/specs/controller-winrt-classes.md). This part is the text rules: which key each class
//! uses per view (WRC-1, WRC-5), switching a view on or off (WRC-7, WRC-8) and its state
//! (WRC-11). The text is read as registry-text-scan.md sections 3.1 to 3.4 describe.
//!
//! The crate touches no file: the controller's glue (`winclasses.rs`) reads and writes
//! `system.reg`, places the DLLs and keeps WRC-9's order. No input may make it panic (the
//! controller aborts on a panic): the lints below are the same set as vmmate-regscan's.
//!
//! `VMMATE_INPUTPANE` is on by default (`0` off): R-WRC-ENGINE confirmed WRC-5's
//! 32-bit key location (`Software\Classes\Wow6432Node\CLSID`) on the reference engine (12 Nov).

#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic
    )
)]

#[cfg(test)]
mod tests;

/// The runtime class served by `vmmate_speech.dll` (switch `VMMATE_SPEECH`).
pub const SPEECH_CLASS: &str = "Windows.Media.SpeechSynthesis.SpeechSynthesizer";
/// The COM class served by `vmmate_inputpane.dll` (switch `VMMATE_INPUTPANE`, on by default, `0` off; see the
/// crate's comment on WRC-5).
pub const INPUTPANE_CLSID: &str = "{D5120AA3-46BA-44C5-822D-CA8092C1FC72}";
/// `DllPath` while the speech class is ours (WRC-8).
pub const SPEECH_DLL: &str = r"C:\windows\system32\vmmate_speech.dll";
/// The `InprocServer32` default value while the input pane class is ours (WRC-7).
pub const INPUTPANE_DLL: &str = r"C:\windows\system32\vmmate_inputpane.dll";
/// The value that keeps the engine's `DllPath` data while ours is in place (WRC-8).
pub const KEPT: &str = "VmmateWineDllPath";
/// Wine's DLL for the speech class, as the end of a path (WRC-1, WRC-8).
const WINE_SPEECH: &str = r"\windows.media.speech.dll";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    Speech,
    InputPane,
}

/// The registry view: the 64-bit one (served from `system32`) or the 32-bit one (from `syswow64`),
/// whose keys lie under a `Wow6432Node` in `system.reg` ([`key_path`]; WRC-1, WRC-5, WRC-6).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum View {
    Bits64,
    Bits32,
}

/// A view's state (WRC-11).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Ours,
    /// Wine's registration, or nobody's.
    Wine,
    /// Somebody else's; left alone.
    Foreign,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Ours => "ours",
            State::Wine => "wine",
            State::Foreign => "foreign",
        }
    }
}

/// The key a class uses in a view, path elements separated by one backslash.
/// The speech class's 32-bit key lies under `Software\Wow6432Node` (WRC-1), the input pane's under
/// `Software\Classes\Wow6432Node` (WRC-5).
pub fn key_path(class: Class, view: View) -> String {
    let wow = match view {
        View::Bits64 => "",
        View::Bits32 => r"Wow6432Node\",
    };
    match class {
        Class::Speech => {
            format!(r"Software\{wow}Microsoft\WindowsRuntime\ActivatableClassId\{SPEECH_CLASS}")
        }
        Class::InputPane => {
            format!(r"Software\Classes\{wow}CLSID\{INPUTPANE_CLSID}\InprocServer32")
        }
    }
}

/// The 32-bit `{clsid}` key's path the engine does not keep (WRC-5a); one there in the text makes
/// the 32-bit view somebody else's (WRC-7).
const INPUTPANE_UNKEPT: &str = r"Software\Wow6432Node\Classes\CLSID";

/// WRC-11: whether a module is reported enabled (its 64-bit view is ours) and, when it is not
/// although the switch is on, why.
pub fn report(on: bool, bits64: State, bits32: State) -> (bool, Option<&'static str>) {
    if bits64 == State::Ours {
        return (true, None);
    }
    if !on {
        return (false, None);
    }
    if bits64 == State::Foreign {
        return (false, Some("the class is registered by somebody else"));
    }
    if bits32 == State::Ours {
        return (false, Some("only the 32-bit file is in place"));
    }
    (false, None)
}

/// A view's state in `text`.
pub fn state(text: &str, class: Class, view: View) -> State {
    Doc::new(text).state(class, view)
}

/// [`Doc::apply`] on one text: the new text and the view's state after it.
pub fn apply(text: &str, class: Class, view: View, on: bool, stamp: u64) -> (String, State) {
    let mut doc = Doc::new(text);
    let st = doc.apply(class, view, on, stamp);
    (doc.text(), st)
}

/// `system.reg` as lines, each with its own line end, parsed once and switched view by view, so
/// an environment build parses the file once whatever it changes.
pub struct Doc {
    lines: Vec<String>,
    /// The line end of new lines: that of the text's first line (CRLF or LF).
    eol: &'static str,
    /// The key lines: index and normalised path (None when it has no closing `]`, REG-15), in order.
    keys: Vec<(usize, Option<String>)>,
}

impl Doc {
    pub fn new(text: &str) -> Doc {
        let lines: Vec<String> = text.split_inclusive('\n').map(str::to_string).collect();
        let eol = if lines.first().is_some_and(|l| l.ends_with("\r\n")) {
            "\r\n"
        } else {
            "\n"
        };
        let keys = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| key_of(l).map(|k| (i, k)))
            .collect();
        Doc { lines, eol, keys }
    }

    pub fn text(&self) -> String {
        self.lines.concat()
    }

    /// A view's state.
    pub fn state(&self, class: Class, view: View) -> State {
        match class {
            Class::Speech => speech_state(self, view),
            Class::InputPane => inputpane_state(self, view),
        }
    }

    /// Switch a view on or off (WRC-7, WRC-8): the view's state after it. `on` is the caller's
    /// whole decision: the module's switch and that view's file in place (WRC-6). `stamp` is written
    /// after a new key line's `]` (the key's time). Every section of a key's path counts: a value
    /// in any of them is the key's. The text keeps its line ends and its final newline (or the lack
    /// of one), so on then off gives it back exactly (WRC-T5).
    pub fn apply(&mut self, class: Class, view: View, on: bool, stamp: u64) -> State {
        match (class, on) {
            (Class::Speech, true) => speech_on(self, view, stamp),
            (Class::Speech, false) => speech_off(self, view),
            (Class::InputPane, true) => inputpane_on(self, view, stamp),
            (Class::InputPane, false) => inputpane_off(self, view),
        }
    }
}

// ---------------------------------------------------------------- the text

/// What a line is (REG-2 to REG-4, REG-13, REG-16).
enum Kind {
    /// A key line (its path: [`key_of`]).
    Key,
    /// A value line: the name (None for the default value) and the data text after `=`.
    Value(Option<String>, String),
    Other,
}

fn white(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r')
}

/// Up to `max` more digits of `radix` after `v`, as one UTF-16 unit (REG-9, REG-10).
fn digits(
    it: &mut std::iter::Peekable<std::str::CharIndices>,
    radix: u32,
    max: usize,
    mut v: u32,
) -> u16 {
    for _ in 0..max {
        let Some(d) = it.peek().and_then(|(_, c)| c.to_digit(radix)) else {
            break;
        };
        v = v * radix + d;
        it.next();
    }
    v as u16
}

/// Decode REG-7 to REG-11 escapes up to the first unescaped `end`: the text and what follows `end`.
fn decode(s: &str, end: char) -> Option<(String, &str)> {
    let mut out: Vec<u16> = Vec::new();
    let mut b = [0u16; 2];
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if c == end {
            return Some((String::from_utf16_lossy(&out), s.get(i + c.len_utf8()..)?));
        }
        if c != '\\' {
            out.extend_from_slice(c.encode_utf16(&mut b));
            continue;
        }
        let (_, e) = it.next()?;
        let unit = match e {
            'a' => 7,
            'b' => 8,
            'e' => 27,
            'f' => 12,
            'n' => 10,
            'r' => 13,
            't' => 9,
            'v' => 11,
            'x' if it.peek().is_some_and(|(_, c)| c.is_ascii_hexdigit()) => {
                digits(&mut it, 16, 4, 0)
            }
            '0'..='7' => digits(&mut it, 8, 2, u32::from(e) - u32::from('0')),
            _ => {
                out.extend_from_slice(e.encode_utf16(&mut b));
                continue;
            }
        };
        out.push(unit);
    }
    None
}

/// A path's elements (REG-14: empty ones dropped), joined by one backslash, ASCII lower case (REG-12).
fn norm(path: &str) -> String {
    path.split('\\')
        .filter(|e| !e.is_empty())
        .collect::<Vec<_>>()
        .join("\\")
        .to_ascii_lowercase()
}

/// Escape a string for a key path or quoted data (REG-7).
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if matches!(c, '\\' | '"') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn kind(line: &str) -> Kind {
    let l = line.trim_start_matches(white);
    if l.starts_with('[') {
        return Kind::Key;
    }
    let (name, rest) = if let Some(r) = l.strip_prefix('@') {
        (None, r)
    } else if let Some(r) = l.strip_prefix('"') {
        match decode(r, '"') {
            Some((n, rest)) => (Some(n), rest),
            None => return Kind::Other,
        }
    } else {
        return Kind::Other;
    };
    match rest.trim_start_matches(white).strip_prefix('=') {
        Some(d) => Kind::Value(name, d.trim_matches(white).to_string()),
        None => Kind::Other,
    }
}

/// String data (`"..."` or `str:"..."`, REG-17), decoded.
fn string_data(d: &str) -> Option<String> {
    let r = d.strip_prefix('"').or_else(|| d.strip_prefix("str:\""))?;
    decode(r, '"').map(|(s, _)| s)
}

/// A key's lines: the key line and every line up to the next key line.
struct Block {
    start: usize,
    end: usize,
}

/// A line's end: CRLF, LF, or none (the last line of a text without a final newline).
fn line_end(l: &str) -> &'static str {
    if l.ends_with("\r\n") {
        "\r\n"
    } else if l.ends_with('\n') {
        "\n"
    } else {
        ""
    }
}

/// A key line's normalised path (None inside when it has no closing `]`); None for other lines.
fn key_of(line: &str) -> Option<Option<String>> {
    let r = line.trim_start_matches(white).strip_prefix('[')?;
    Some(decode(r, ']').map(|(p, _)| norm(&p)))
}

impl Doc {
    fn line(&self, i: usize) -> &str {
        self.lines.get(i).map_or("", String::as_str)
    }

    /// Every block whose path is `path` (normalised), in text order.
    fn blocks(&self, path: &str) -> Vec<Block> {
        let mut out = vec![];
        for (n, (start, k)) in self.keys.iter().enumerate() {
            if k.as_deref() == Some(path) {
                let end = self.keys.get(n + 1).map_or(self.lines.len(), |(j, _)| *j);
                out.push(Block { start: *start, end });
            }
        }
        out
    }

    /// Whether any key lies below `path` (normalised).
    fn has_subkeys(&self, path: &str) -> bool {
        let under = format!("{path}\\");
        self.keys
            .iter()
            .any(|(_, k)| k.as_deref().is_some_and(|p| p.starts_with(&under)))
    }

    /// The blocks' value lines: line index, name, data.
    fn values(&self, bs: &[Block]) -> Vec<(usize, Option<String>, String)> {
        bs.iter()
            .flat_map(|b| b.start + 1..b.end)
            .filter_map(|i| match kind(self.line(i)) {
                Kind::Value(n, d) => Some((i, n, d)),
                _ => None,
            })
            .collect()
    }

    /// The blocks' values named `name` (any case), in text order.
    fn named(&self, bs: &[Block], name: &str) -> Vec<(usize, String)> {
        self.values(bs)
            .into_iter()
            .filter(|(_, n, _)| n.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name)))
            .map(|(i, _, d)| (i, d))
            .collect()
    }

    /// Where a new value line of the block goes: after its last line that is not blank.
    fn insert_at(&self, b: &Block) -> usize {
        (b.start..b.end)
            .rev()
            .find(|&i| !self.line(i).trim_matches(white).is_empty())
            .map_or(b.start + 1, |i| i + 1)
    }

    /// Insert lines (given without their line end) before line `at`. At the end of a text without
    /// a final newline, the text stays without one.
    fn insert(&mut self, at: usize, contents: &[String]) {
        let eol = self.eol;
        let at = at.min(self.lines.len());
        let open =
            at == self.lines.len() && self.lines.last().is_some_and(|l| line_end(l).is_empty());
        if open && let Some(l) = self.lines.last_mut() {
            l.push_str(eol);
        }
        let mut new: Vec<String> = contents.iter().map(|c| format!("{c}{eol}")).collect();
        if open && let Some(l) = new.last_mut() {
            l.truncate(l.len().saturating_sub(eol.len()));
        }
        let n = new.len();
        let k = self.keys.partition_point(|(i, _)| *i < at);
        for e in self.keys.iter_mut().skip(k) {
            e.0 += n;
        }
        let added: Vec<_> = new
            .iter()
            .enumerate()
            .filter_map(|(j, l)| key_of(l).map(|p| (at + j, p)))
            .collect();
        self.keys.splice(k..k, added);
        self.lines.splice(at..at, new);
    }

    /// Remove lines `start..end`. A text without a final newline stays without one.
    fn remove(&mut self, start: usize, end: usize) {
        let end = end.min(self.lines.len());
        if start >= end {
            return;
        }
        let open =
            end == self.lines.len() && self.lines.last().is_some_and(|l| line_end(l).is_empty());
        self.lines.drain(start..end);
        if open && let Some(l) = self.lines.last_mut() {
            let n = l.len().saturating_sub(line_end(l).len());
            l.truncate(n);
        }
        self.keys.retain(|(i, _)| *i < start || *i >= end);
        for e in &mut self.keys {
            if e.0 >= end {
                e.0 -= end - start;
            }
        }
    }

    /// Replace a value line's content, keeping its line end.
    fn set(&mut self, i: usize, content: &str) {
        if key_of(self.line(i)).is_some() || key_of(content).is_some() {
            return;
        }
        if let Some(l) = self.lines.get_mut(i) {
            *l = format!("{content}{}", line_end(l));
        }
    }

    /// Remove lines by index (any order).
    fn remove_lines(&mut self, mut at: Vec<usize>) {
        at.sort_unstable();
        at.dedup();
        for i in at.into_iter().rev() {
            self.remove(i, i + 1);
        }
    }

    /// A new key with `values` at the end of the text, after a blank line.
    fn append_key(&mut self, path: &str, stamp: u64, values: &[String]) {
        let mut lines = vec![String::new(), format!("[{}] {stamp}", escape(path))];
        lines.extend(values.iter().cloned());
        self.insert(self.lines.len(), &lines);
    }

    /// Remove blocks, the last first; a block at the end of the text takes the blank line before
    /// it along, so that a key [`Doc::append_key`] added comes out again as it went in.
    fn remove_blocks(&mut self, bs: &[Block]) {
        for b in bs.iter().rev() {
            let mut start = b.start;
            let end = b.end.min(self.lines.len());
            if end == self.lines.len() && start > 0 && matches!(self.line(start - 1), "\n" | "\r\n")
            {
                start -= 1;
            }
            self.remove(start, end);
        }
    }
}

/// A value line without its line end.
fn value_line(name: Option<&str>, data: &str) -> String {
    match name {
        Some(n) => format!("\"{}\"={data}", escape(n)),
        None => format!("@={data}"),
    }
}

fn quoted(s: &str) -> String {
    format!("\"{}\"", escape(s))
}

// ---------------------------------------------------------------- the input pane (WRC-7)

fn inputpane_ours(doc: &Doc, bs: &[Block]) -> bool {
    let v = doc.values(bs);
    v.len() == 2
        && v.iter().any(|(_, n, d)| {
            n.is_none() && string_data(d).is_some_and(|s| s.eq_ignore_ascii_case(INPUTPANE_DLL))
        })
        && v.iter().any(|(_, n, d)| {
            n.as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case("ThreadingModel"))
                && string_data(d).is_some_and(|s| s.eq_ignore_ascii_case("Both"))
        })
}

/// WRC-7: somebody else's when the `{clsid}` key holds a value or any key but our `InprocServer32`
/// (a `LocalServer32`, `TreatAs`, a subkey of `InprocServer32`, ...), when `InprocServer32` holds
/// anything but our two values, or, for the 32-bit view, when a `{clsid}` key lies at WRC-5a's
/// unkept path.
fn inputpane_state(doc: &Doc, view: View) -> State {
    let path = norm(&key_path(Class::InputPane, view));
    let clsid = path.rsplit_once('\\').map_or(path.as_str(), |(p, _)| p);
    let unkept = norm(&format!(r"{INPUTPANE_UNKEPT}\{INPUTPANE_CLSID}"));
    let other_key = doc.keys.iter().any(|(_, k)| {
        k.as_deref().is_some_and(|k| {
            k.strip_prefix(clsid)
                .is_some_and(|r| r.starts_with('\\') && k != path)
        })
    });
    if other_key
        || !doc.values(&doc.blocks(clsid)).is_empty()
        || (view == View::Bits32 && (!doc.blocks(&unkept).is_empty() || doc.has_subkeys(&unkept)))
    {
        return State::Foreign;
    }
    let bs = doc.blocks(&path);
    if doc.values(&bs).is_empty() {
        State::Wine
    } else if inputpane_ours(doc, &bs) {
        State::Ours
    } else {
        State::Foreign
    }
}

fn inputpane_on(doc: &mut Doc, view: View, stamp: u64) -> State {
    let st = inputpane_state(doc, view);
    if st != State::Wine {
        return st;
    }
    let values = [
        value_line(None, &quoted(INPUTPANE_DLL)),
        value_line(Some("ThreadingModel"), &quoted("Both")),
    ];
    let path = key_path(Class::InputPane, view);
    match doc.blocks(&norm(&path)).last() {
        Some(b) => {
            let at = doc.insert_at(b);
            doc.insert(at, &values);
        }
        None => doc.append_key(&path, stamp, &values),
    }
    State::Ours
}

fn inputpane_off(doc: &mut Doc, view: View) -> State {
    let st = inputpane_state(doc, view);
    if st != State::Ours {
        return st;
    }
    let path = norm(&key_path(Class::InputPane, view));
    let bs = doc.blocks(&path);
    doc.remove_blocks(&bs);
    let clsid = path
        .rsplit_once('\\')
        .map_or(path.as_str(), |(p, _)| p)
        .to_string();
    let bs = doc.blocks(&clsid);
    if doc.values(&bs).is_empty() && !doc.has_subkeys(&clsid) {
        doc.remove_blocks(&bs);
    }
    State::Wine
}

// ---------------------------------------------------------------- the speech class (WRC-8)

fn dll_state(data: &str) -> State {
    match string_data(data) {
        Some(s) if s.eq_ignore_ascii_case(SPEECH_DLL) => State::Ours,
        Some(s) if s.to_ascii_lowercase().ends_with(WINE_SPEECH) => State::Wine,
        _ => State::Foreign,
    }
}

/// Every `DllPath` of the key counts: one naming another DLL makes it somebody else's.
fn speech_state(doc: &Doc, view: View) -> State {
    let bs = doc.blocks(&norm(&key_path(Class::Speech, view)));
    let states: Vec<State> = doc
        .named(&bs, "DllPath")
        .iter()
        .map(|(_, d)| dll_state(d))
        .collect();
    if states.contains(&State::Foreign) {
        State::Foreign
    } else if states.contains(&State::Ours) {
        State::Ours
    } else {
        State::Wine
    }
}

fn speech_on(doc: &mut Doc, view: View, stamp: u64) -> State {
    let st = speech_state(doc, view);
    if st != State::Wine {
        return st;
    }
    let path = key_path(Class::Speech, view);
    let ours = value_line(Some("DllPath"), &quoted(SPEECH_DLL));
    let bs = doc.blocks(&norm(&path));
    if bs.is_empty() {
        doc.append_key(&path, stamp, &[ours]);
        return State::Ours;
    }
    let kept = doc.named(&bs, KEPT).into_iter().map(|(i, _)| i).collect();
    doc.remove_lines(kept);
    let bs = doc.blocks(&norm(&path));
    match doc.named(&bs, "DllPath").pop() {
        Some((i, data)) => {
            doc.set(i, &ours);
            doc.insert(i + 1, &[value_line(Some(KEPT), &data)]);
        }
        None => {
            if let Some(b) = bs.last() {
                let at = doc.insert_at(b);
                doc.insert(at, &[ours]);
            }
        }
    }
    State::Ours
}

fn speech_off(doc: &mut Doc, view: View) -> State {
    let path = norm(&key_path(Class::Speech, view));
    let st = speech_state(doc, view);
    let bs = doc.blocks(&path);
    let mut drop: Vec<usize> = doc.named(&bs, KEPT).iter().map(|(i, _)| *i).collect();
    if st != State::Ours {
        doc.remove_lines(drop);
        return st;
    }
    let kept = doc.named(&bs, KEPT).pop().map(|(_, d)| d);
    let mut ours: Vec<usize> = doc
        .named(&bs, "DllPath")
        .into_iter()
        .filter(|(_, d)| dll_state(d) == State::Ours)
        .map(|(i, _)| i)
        .collect();
    if let (Some(i), Some(data)) = (ours.last().copied(), kept) {
        doc.set(i, &value_line(Some("DllPath"), &data));
        ours.pop();
    }
    drop.extend(ours);
    doc.remove_lines(drop);
    let bs = doc.blocks(&path);
    if doc.values(&bs).is_empty() && !doc.has_subkeys(&path) {
        doc.remove_blocks(&bs);
    }
    speech_state(doc, view)
}
