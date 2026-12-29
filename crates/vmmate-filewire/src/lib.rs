// SPDX-License-Identifier: GPL-3.0-or-later (see the root LICENSE)
//! The file dialog protocol (docs/designs/file-dialogs.md): the request and response files between
//! the Windows comdlg32 module and the broker, and the records between the broker and the panel
//! helper. Text records, one `key=value` per line, values percent-escaped. The Windows side is
//! hostile to the broker, so everything here is capped and every parse returns `None` rather than
//! panicking (`panic=abort` would end the broker, or the app on the Windows side).

#[cfg(unix)]
pub mod unix;

/// Where the mailbox is, below the environment directory.
pub const MAILBOX_REL: &str = "drive_c/ProgramData/vmmate/filedialogs";
/// The same folder as the guest names it, below `%ProgramData%`.
pub const MAILBOX_GUEST_REL: &str = "vmmate\\filedialogs";
/// The broker rewrites this file while it runs (seconds of heartbeat in [`HEARTBEAT_S`]).
pub const ALIVE_FILE: &str = "alive";
/// How often the broker rewrites [`ALIVE_FILE`].
pub const HEARTBEAT_S: u64 = 5;
/// A heartbeat older than this: no broker. Three beats, so one slow disk write is no failure.
pub const STALE_S: u64 = 15;
/// How long the guest waits for the broker to pick a request up before it goes to Wine's dialog.
pub const ACK_WAIT_MS: u32 = 2000;

/// Largest record on either channel.
pub const MAX_RECORD: usize = 256 * 1024;
/// Most lines in a record.
pub const MAX_FIELDS: usize = 4096;
/// Most filters in a request; the rest are dropped.
pub const MAX_FILTERS: usize = 64;
/// Most patterns in one filter; the rest are dropped.
pub const MAX_PATTERNS: usize = 64;
/// Longest text field, in chars (title, app, filter name, pattern, name). The rest is cut.
pub const MAX_TEXT: usize = 512;
/// Longest Windows path field, in chars.
pub const MAX_PATH_FIELD: usize = 4096;
/// Most files one response returns.
pub const MAX_PICKS: usize = 256;

/// A request id: 16 lower-case hex digits, and so safe in a file name.
pub fn valid_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// The request file of `id` (written by the guest under a temporary name, then renamed).
pub fn request_name(id: &str) -> String {
    format!("req-{id}")
}

/// The file that says the broker has the request.
pub fn ack_name(id: &str) -> String {
    format!("ack-{id}")
}

/// The response file of `id`.
pub fn response_name(id: &str) -> String {
    format!("resp-{id}")
}

/// The id of a request file's name, if it is one.
pub fn id_of_request(name: &str) -> Option<&str> {
    name.strip_prefix("req-").filter(|id| valid_id(id))
}

/// Append `value` escaped: `%`, control characters and DEL as `%XX` of their bytes.
fn escape_into(out: &mut String, value: &str) {
    for ch in value.chars() {
        let c = ch as u32;
        if ch == '%' || c < 0x20 || c == 0x7f {
            out.push('%');
            out.push(hex_digit((c >> 4) as u8));
            out.push(hex_digit((c & 15) as u8));
        } else {
            out.push(ch);
        }
    }
}

fn hex_digit(n: u8) -> char {
    char::from_digit(u32::from(n & 15), 16).unwrap_or('0')
}

fn unescape(s: &str) -> Option<String> {
    if !s.contains('%') {
        return Some(s.to_string());
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(ch) = it.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        let hi = it.next()?.to_digit(16)?;
        let lo = it.next()?.to_digit(16)?;
        out.push(char::from_u32(hi * 16 + lo)?);
    }
    Some(out)
}

/// One record: ordered `key=value` fields; a key may repeat (lists).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Record(pub Vec<(String, String)>);

impl Record {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a field.
    pub fn put(&mut self, key: &str, value: &str) -> &mut Self {
        self.0.push((key.to_string(), value.to_string()));
        self
    }

    /// The first value of `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// Every value of `key`, in order.
    pub fn all<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.0
            .iter()
            .filter(move |(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// The record as text. A key is ours and never needs escaping.
    #[must_use]
    pub fn encode(&self) -> String {
        let mut out = String::new();
        for (k, v) in &self.0 {
            out.push_str(k);
            out.push('=');
            escape_into(&mut out, v);
            out.push('\n');
        }
        out
    }

    /// Parse; `None` for anything over the caps, not UTF-8, or not made of `key=value` lines.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_RECORD {
            return None;
        }
        let text = core::str::from_utf8(bytes).ok()?;
        let mut fields = Vec::new();
        for line in text.split('\n') {
            if line.is_empty() {
                continue;
            }
            if fields.len() >= MAX_FIELDS {
                return None;
            }
            let (k, v) = line.split_once('=')?;
            fields.push((k.to_string(), unescape(v)?));
        }
        Some(Self(fields))
    }
}

/// At most `max` chars of `s` (never splits a char).
#[must_use]
pub fn cap(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Open or save.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Open,
    Save,
}

/// One entry of OPENFILENAME's filter list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    pub name: String,
    pub patterns: Vec<String>,
}

/// What the guest asks for. Every field is the guest's word: text to show after escaping, or a
/// hint. None of it is a host path.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Request {
    pub kind: Kind,
    pub multi: bool,
    pub title: String,
    pub app: String,
    pub filters: Vec<Filter>,
    /// 1-based, as `nFilterIndex`; 0 or out of range means the first.
    pub filter_index: u32,
    pub def_ext: String,
    pub default_name: String,
    /// A Windows path; honoured only when it names a folder the broker made.
    pub initial_dir: String,
    /// The caller is an ANSI export: names must survive any code page.
    pub ascii_names: bool,
    /// A folder is wanted (IFileOpenDialog FOS_PICKFOLDERS).
    pub folders: bool,
}

impl Request {
    /// The request as text.
    #[must_use]
    pub fn encode(&self) -> String {
        let mut r = Record::new();
        r.put(
            "kind",
            match self.kind {
                Kind::Open => "open",
                Kind::Save => "save",
            },
        );
        r.put("multi", if self.multi { "1" } else { "0" });
        r.put("title", cap(&self.title, MAX_TEXT));
        r.put("app", cap(&self.app, MAX_TEXT));
        for f in self.filters.iter().take(MAX_FILTERS) {
            r.put("filter", cap(&f.name, MAX_TEXT));
            for p in f.patterns.iter().take(MAX_PATTERNS) {
                r.put("pattern", cap(p, MAX_TEXT));
            }
        }
        r.put("filter_index", &self.filter_index.to_string());
        r.put("def_ext", cap(&self.def_ext, MAX_TEXT));
        r.put("default_name", cap(&self.default_name, MAX_TEXT));
        r.put("initial_dir", cap(&self.initial_dir, MAX_PATH_FIELD));
        r.put("ascii_names", if self.ascii_names { "1" } else { "0" });
        r.put("folders", if self.folders { "1" } else { "0" });
        r.encode()
    }

    /// Parse and cap a request the guest wrote. `None` for a damaged one.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let rec = Record::parse(bytes)?;
        let text = |k: &str, max: usize| cap(rec.get(k).unwrap_or(""), max).to_string();
        let kind = match rec.get("kind")? {
            "open" => Kind::Open,
            "save" => Kind::Save,
            _ => return None,
        };
        let mut filters: Vec<Filter> = Vec::new();
        for (k, v) in &rec.0 {
            match k.as_str() {
                "filter" if filters.len() < MAX_FILTERS => filters.push(Filter {
                    name: cap(v, MAX_TEXT).to_string(),
                    patterns: Vec::new(),
                }),
                "pattern" => {
                    if let Some(f) = filters.last_mut()
                        && f.patterns.len() < MAX_PATTERNS
                    {
                        f.patterns.push(cap(v, MAX_TEXT).to_string());
                    }
                }
                _ => {}
            }
        }
        Some(Self {
            kind,
            multi: rec.get("multi") == Some("1"),
            title: text("title", MAX_TEXT),
            app: text("app", MAX_TEXT),
            filters,
            filter_index: rec
                .get("filter_index")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            def_ext: text("def_ext", MAX_TEXT),
            default_name: text("default_name", MAX_TEXT),
            initial_dir: text("initial_dir", MAX_PATH_FIELD),
            ascii_names: rec.get("ascii_names") == Some("1"),
            folders: rec.get("folders") == Some("1"),
        })
    }
}

/// The broker's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    /// The person picked: the Windows folder and the file names in it (at least one), and the
    /// 1-based filter the pick matches (0: none known; the app keeps its own index).
    Picked {
        dir: String,
        names: Vec<String>,
        filter: u32,
    },
    /// The person cancelled (or the panel was refused): FALSE with CommDlgExtendedError 0.
    Cancel,
    /// The person chose Windows files: Wine's dialog takes the call.
    UseWine,
}

impl Response {
    /// The response as text.
    #[must_use]
    pub fn encode(&self) -> String {
        let mut r = Record::new();
        match self {
            Self::Picked { dir, names, filter } => {
                r.put("status", "picked");
                r.put("dir", dir);
                for n in names {
                    r.put("name", n);
                }
                if *filter != 0 {
                    r.put("filter", &filter.to_string());
                }
            }
            Self::Cancel => {
                r.put("status", "cancel");
            }
            Self::UseWine => {
                r.put("status", "wine");
            }
        }
        r.encode()
    }

    /// Parse a response. `None` for a damaged one, which includes a pick with no name, too many
    /// names, or a name holding a separator.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let rec = Record::parse(bytes)?;
        match rec.get("status")? {
            "cancel" => Some(Self::Cancel),
            "wine" => Some(Self::UseWine),
            "picked" => {
                let dir = rec.get("dir")?;
                let names: Vec<String> = rec.all("name").map(str::to_string).collect();
                let bad = names.is_empty()
                    || names.len() > MAX_PICKS
                    || dir.is_empty()
                    || names
                        .iter()
                        .any(|n| n.is_empty() || n.contains(['\\', '/', '\0']));
                let filter = rec
                    .get("filter")
                    .and_then(|f| f.parse::<u32>().ok())
                    .filter(|f| *f as usize <= MAX_FILTERS)
                    .unwrap_or(0);
                (!bad).then(|| Self::Picked {
                    dir: dir.to_string(),
                    names,
                    filter,
                })
            }
            _ => None,
        }
    }
}

/// The broker to the panel helper: what to show.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PanelSpec {
    pub kind: Kind,
    pub multi: bool,
    pub folders: bool,
    /// Already made safe to show.
    pub title: String,
    /// Already made safe to show: why this panel is here.
    pub message: String,
    /// Bare extensions without a dot; empty means every file.
    pub exts: Vec<String>,
    /// A host folder the broker chose (never the guest's word).
    pub start_dir: Option<String>,
    /// Save only: already reduced to one file name.
    pub default_name: String,
}

impl PanelSpec {
    /// As a record for the helper.
    #[must_use]
    pub fn to_record(&self) -> Record {
        let mut r = Record::new();
        r.put(
            "op",
            match self.kind {
                Kind::Open => "open",
                Kind::Save => "save",
            },
        );
        r.put("multi", if self.multi { "1" } else { "0" });
        r.put("folders", if self.folders { "1" } else { "0" });
        r.put("title", &self.title);
        r.put("message", &self.message);
        for e in &self.exts {
            r.put("ext", e);
        }
        if let Some(d) = &self.start_dir {
            r.put("start_dir", d);
        }
        r.put("default_name", &self.default_name);
        r
    }

    /// From the broker's record (`None` if it is no panel request).
    #[must_use]
    pub fn from_record(r: &Record) -> Option<Self> {
        let kind = match r.get("op")? {
            "open" => Kind::Open,
            "save" => Kind::Save,
            _ => return None,
        };
        Some(Self {
            kind,
            multi: r.get("multi") == Some("1"),
            folders: r.get("folders") == Some("1"),
            title: r.get("title").unwrap_or("").to_string(),
            message: r.get("message").unwrap_or("").to_string(),
            exts: r.all("ext").map(str::to_string).collect(),
            start_dir: r.get("start_dir").map(str::to_string),
            default_name: r.get("default_name").unwrap_or("").to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Request {
        Request {
            kind: Kind::Save,
            multi: true,
            title: "T=1\nsecond%line".into(),
            app: "Notepad".into(),
            filters: vec![
                Filter {
                    name: "Text".into(),
                    patterns: vec!["*.txt".into(), "*.log".into()],
                },
                Filter {
                    name: "All".into(),
                    patterns: vec!["*.*".into()],
                },
            ],
            filter_index: 2,
            def_ext: "txt".into(),
            default_name: "a b.txt".into(),
            initial_dir: "C:\\users\\vmmate".into(),
            ascii_names: true,
            folders: false,
        }
    }

    #[test]
    fn request_round_trips_with_control_characters() {
        let r = sample();
        assert_eq!(Request::parse(r.encode().as_bytes()), Some(r));
    }

    #[test]
    fn a_value_cannot_add_a_field() {
        let r = Request {
            title: "x\ndefault_name=/etc/passwd\nkind=save".into(),
            ..Default::default()
        };
        let p = Request::parse(r.encode().as_bytes()).unwrap();
        assert_eq!(p.kind, Kind::Open);
        assert_eq!(p.default_name, "");
        assert_eq!(p.title, r.title);
    }

    #[test]
    fn hostile_requests_parse_to_none_or_capped() {
        for bad in [
            &b"\xff\xfe"[..],
            b"no equals sign\n",
            b"kind=open\ntitle=%zz\n",
            b"kind=open\ntitle=%4\n",
            b"kind=nonsense\n",
            b"title=no kind\n",
        ] {
            assert_eq!(Request::parse(bad), None, "{bad:?}");
        }
        assert_eq!(Request::parse(&vec![b'a'; MAX_RECORD + 1]), None);
        let many = "a=b\n".repeat(MAX_FIELDS + 1);
        assert_eq!(Record::parse(many.as_bytes()), None);

        let long = format!("kind=open\ntitle={}\n", "é".repeat(MAX_TEXT * 2));
        let p = Request::parse(long.as_bytes()).unwrap();
        assert_eq!(p.title.chars().count(), MAX_TEXT);

        let mut text = String::from("kind=open\n");
        for i in 0..(MAX_FILTERS + 5) {
            text.push_str(&format!("filter=f{i}\n"));
        }
        for i in 0..(MAX_PATTERNS + 5) {
            text.push_str(&format!("pattern=p{i}\n"));
        }
        let p = Request::parse(text.as_bytes()).unwrap();
        assert_eq!(p.filters.len(), MAX_FILTERS);
        assert_eq!(p.filters[MAX_FILTERS - 1].patterns.len(), MAX_PATTERNS);
    }

    #[test]
    fn a_pattern_before_any_filter_is_dropped() {
        let p = Request::parse(b"kind=open\npattern=*.x\n").unwrap();
        assert!(p.filters.is_empty());
    }

    #[test]
    fn response_round_trips_and_refuses_bad_names() {
        let r = Response::Picked {
            dir: "C:\\users\\vmmate\\Mac Files\\ab".into(),
            names: vec!["a.txt".into(), "é b.txt".into()],
            filter: 2,
        };
        assert_eq!(Response::parse(r.encode().as_bytes()), Some(r));
        let f = |s: &[u8]| match Response::parse(s) {
            Some(Response::Picked { filter, .. }) => filter,
            other => panic!("{other:?}"),
        };
        assert_eq!(f(b"status=picked\ndir=C:\\\nname=a\n"), 0);
        assert_eq!(f(b"status=picked\ndir=C:\\\nname=a\nfilter=x\n"), 0);
        assert_eq!(
            f(b"status=picked\ndir=C:\\\nname=a\nfilter=65\n"),
            0,
            "beyond MAX_FILTERS"
        );
        assert_eq!(f(b"status=picked\ndir=C:\\\nname=a\nfilter=3\n"), 3);
        assert_eq!(
            Response::parse(Response::Cancel.encode().as_bytes()),
            Some(Response::Cancel)
        );
        assert_eq!(
            Response::parse(Response::UseWine.encode().as_bytes()),
            Some(Response::UseWine)
        );
        for bad in [
            &b"status=picked\ndir=C:\\\n"[..],
            b"status=picked\nname=a\n",
            b"status=picked\ndir=C:\\\nname=..\\x\n",
            b"status=picked\ndir=C:\\\nname=a/b\n",
            b"status=picked\ndir=C:\\\nname=\n",
            b"status=weird\n",
            b"",
        ] {
            assert_eq!(Response::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn ids_are_safe_file_names() {
        assert!(valid_id("0123456789abcdef"));
        for bad in [
            "",
            "0123456789abcde",
            "0123456789ABCDEF",
            "../../../../etc/x",
            "0123456789abcdeg",
        ] {
            assert!(!valid_id(bad), "{bad}");
        }
        assert_eq!(
            id_of_request("req-0123456789abcdef"),
            Some("0123456789abcdef")
        );
        assert_eq!(id_of_request("req-../x"), None);
        assert_eq!(id_of_request("ack-0123456789abcdef"), None);
    }

    #[test]
    fn panel_spec_round_trips() {
        let s = PanelSpec {
            kind: Kind::Save,
            multi: false,
            folders: false,
            title: "t".into(),
            message: "m".into(),
            exts: vec!["txt".into()],
            start_dir: Some("/Users/x/Documents".into()),
            default_name: "a.txt".into(),
        };
        let r = Record::parse(s.to_record().encode().as_bytes()).unwrap();
        assert_eq!(PanelSpec::from_record(&r), Some(s));
    }

    #[test]
    fn cap_never_splits_a_char() {
        assert_eq!(cap("éééé", 2), "éé");
        assert_eq!(cap("ab", 5), "ab");
    }
}
