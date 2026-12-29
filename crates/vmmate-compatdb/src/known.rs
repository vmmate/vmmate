//! Known crash issues (docs/designs/crash-reports.md "Signatures"): crash
//! signatures (vmmate-crashsig) we have seen, matched to an issue id, a note and, when one is known,
//! a profile setting to try. The controller matches a run's crash against it only with
//! VMMATE_CRASH_SIG=1 (crash.rs).
//!
//! The table is its own embedded file, data/known-issues.json, not a field of compatdb.json:
//! compatdb.json refuses unknown top-level fields, so a new field there would make the testers'
//! builds refuse every later signed DB update. It ships inside the app only (signed with it); it
//! is not on the update feed. Format: {"format": 1, "issues": [row, ...]}. A row that does not
//! parse or validate (an unknown field, a value outside the profile registry, a pattern too broad)
//! is skipped and reported ([Table::skipped]); the rest loads. Only an unknown "format" refuses the
//! whole file.
//!
//! A row's pattern must name a module, a frame, a stub's function, or a program together with an
//! exception: a row that would flag every crash of a program, or every access violation, is
//! refused. Every present field must equal the signature's; the most specific row wins (a row
//! naming a frame or RVA over one naming a module, over a stub's function, over a program with an
//! exception; then most fields, the narrowest RVA range, the lowest id). A suggested profile setting is a
//! key and value the profile reader knows (profile.rs: graphics.* and switches); build-compatdb.py
//! --check checks the same rows against the KEY_SINCE / VALUE_SINCE registry. Data only: no field
//! drives an action; the controller only reports the match.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vmmate_crashsig::{Kind, Signature};

use crate::profile::{Graphics, Switch};

/// The format this build reads.
pub const KNOWN_FORMAT: u32 = 1;
/// Largest table accepted.
pub const MAX_KNOWN_BYTES: usize = 512 << 10;
/// Most rows kept.
pub const MAX_ISSUES: usize = 2048;
const MAX_NOTE: usize = 400;
const MAX_FIELD: usize = 128;
const MAX_ID: usize = 32;

static BUNDLED: &str = include_str!("../data/known-issues.json");

/// The graphics keys a row may suggest (profile.rs Graphics; graphics.d3d_a8 has no released
/// reader yet: KEY_SINCE None in build-compatdb.py).
pub const SUGGEST_GRAPHICS: &[&str] = &[
    "d3d11",
    "d3d12",
    "d3d9",
    "d3d8",
    "ddraw",
    "d3d_ec",
    "upscale",
    "upscale_scale",
    "present_filter",
];

/// What a row matches. Absent fields match anything.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pattern {
    /// windows, host, dotnet, java or delphi.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exception: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The faulting module (normalised as vmmate-crashsig's module_name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    /// The faulting RVA's inclusive range (needs module), as numbers or "0x" hex strings.
    #[serde(
        default,
        deserialize_with = "rva_range",
        skip_serializing_if = "Option::is_none"
    )]
    pub rva: Option<[u64; 2]>,
    /// A frame token any of the signature's frames must equal (module+0xRVA or module!symbol).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
    /// The program's file name (case-insensitive); a trailing '*' matches a prefix
    /// ("rufus*" for rufus-4.5.exe).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

/// A profile setting to try.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suggestion {
    /// "graphics.<field>" or "switches".
    pub key: String,
    pub value: String,
}

/// One known issue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Issue {
    pub id: String,
    #[serde(rename = "match")]
    pub pattern: Pattern,
    pub note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<Suggestion>,
    /// Where it was seen (a report, a pass).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// For our grouping only: never shown to a person as a known issue.
    #[serde(default)]
    pub internal: bool,
}

/// A row that was skipped and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkippedRow {
    pub index: usize,
    pub id: Option<String>,
    pub reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileIn {
    format: u32,
    #[serde(default)]
    issues: Vec<Value>,
}

/// The known-issue table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Table {
    pub issues: Vec<Issue>,
    pub skipped: Vec<SkippedRow>,
}

/// An RVA bound: a JSON number or a "0x..." string (RVAs are read in hex).
#[derive(Deserialize)]
#[serde(untagged)]
enum Bound {
    Number(u64),
    Hex(String),
}

fn rva_range<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<[u64; 2]>, D::Error> {
    let Some([lo, hi]) = Option::<[Bound; 2]>::deserialize(d)? else {
        return Ok(None);
    };
    let v = |b: Bound| match b {
        Bound::Number(n) => Ok(n),
        Bound::Hex(h) => h
            .strip_prefix("0x")
            .filter(|x| !x.is_empty() && x.len() <= 16)
            .and_then(|x| u64::from_str_radix(x, 16).ok())
            .ok_or_else(|| serde::de::Error::custom("an RVA is a number or a 0x hex string")),
    };
    Ok(Some([v(lo)?, v(hi)?]))
}

fn short_ok(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}

/// Whether a suggested setting is one the profile reader takes (the value parsed by profile.rs's
/// own types, so a value the reader would refuse is refused here).
pub fn suggestion_ok(s: &Suggestion) -> bool {
    if !short_ok(&s.value, MAX_FIELD) {
        return false;
    }
    if s.key == "switches" {
        return Switch::parse(&s.value).is_some();
    }
    let Some(leaf) = s.key.strip_prefix("graphics.") else {
        return false;
    };
    if !SUGGEST_GRAPHICS.contains(&leaf) {
        return false;
    }
    let v = match s.value.as_str() {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        n if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.len() <= 3 => {
            Value::from(n.parse::<u64>().unwrap_or(0))
        }
        t => Value::String(t.to_string()),
    };
    let mut m = serde_json::Map::new();
    m.insert(leaf.to_string(), v);
    let Ok(g) = serde_json::from_value::<Graphics>(Value::Object(m)) else {
        return false;
    };
    match g.upscale_scale {
        Some(p) => crate::profile::UPSCALE_SCALES.contains(&p),
        None => true,
    }
}

/// Why a row is not valid, or None.
pub fn invalid(i: &Issue) -> Option<String> {
    let p = &i.pattern;
    if !short_ok(&i.id, MAX_ID)
        || !i
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Some("id: 1-32 of [A-Za-z0-9_-]".into());
    }
    if !short_ok(&i.note, MAX_NOTE) {
        return Some("note: 1-400 characters, no control characters".into());
    }
    if let Some(e) = &i.evidence
        && !short_ok(e, MAX_NOTE)
    {
        return Some("evidence: 1-400 characters".into());
    }
    for (name, f) in [
        ("kind", &p.kind),
        ("exception", &p.exception),
        ("detail", &p.detail),
        ("module", &p.module),
        ("frame", &p.frame),
        ("program", &p.program),
    ] {
        if let Some(v) = f
            && !short_ok(v, MAX_FIELD)
        {
            return Some(format!("match.{name}: 1-128 characters"));
        }
    }
    if let Some(k) = &p.kind
        && Kind::parse(k).is_none()
    {
        return Some(format!("match.kind: unknown kind {k:?}"));
    }
    if let Some(m) = &p.module
        && (vmmate_crashsig::module_name(m) != *m || m == "?")
    {
        return Some(format!(
            "match.module: {m:?} is not a normalised module name"
        ));
    }
    if let Some([lo, hi]) = p.rva {
        if p.module.is_none() {
            return Some("match.rva needs match.module".into());
        }
        if lo > hi {
            return Some("match.rva: [lo, hi] with lo <= hi".into());
        }
    }
    let stub = p.exception.as_deref() == Some("stub") && p.detail.is_some();
    let specific = p.module.is_some()
        || p.frame.is_some()
        || stub
        || (p.program.is_some() && p.exception.is_some());
    if !specific {
        return Some(
            "match: needs a module, a frame, a stub's function, or a program with an exception"
                .into(),
        );
    }
    if let Some(prog) = &p.program
        && prog.trim_end_matches('*').is_empty()
    {
        return Some("match.program: a name or a prefix with '*'".into());
    }
    if let Some(s) = &i.profile
        && !suggestion_ok(s)
    {
        return Some(format!(
            "profile: {}={} is not a setting the profile reader takes",
            s.key, s.value
        ));
    }
    None
}

fn program_matches(pattern: &str, program: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let program = program.to_ascii_lowercase();
    match pattern.strip_suffix('*') {
        Some(prefix) => program.starts_with(prefix),
        None => program == pattern,
    }
}

/// Whether a row matches a signature (every present field equal).
pub fn matches(p: &Pattern, s: &Signature) -> bool {
    let eq = |want: &Option<String>, have: Option<&str>| match want {
        None => true,
        Some(w) => have == Some(w.as_str()),
    };
    eq(&p.kind, Some(s.kind.text()))
        && eq(&p.exception, Some(&s.exception))
        && eq(&p.detail, s.detail.as_deref())
        && eq(&p.module, s.module.as_deref())
        && p.rva
            .is_none_or(|[lo, hi]| s.rva.is_some_and(|r| lo <= r && r <= hi))
        && p.frame
            .as_ref()
            .is_none_or(|f| s.frame_tokens().iter().any(|t| t == f))
        && p.program.as_ref().is_none_or(|w| {
            s.program
                .as_deref()
                .is_some_and(|have| program_matches(w, have))
        })
}

/// A row's tier: what kind of evidence it rests on. A row naming the code (a frame or an RVA)
/// outranks one naming a module, which outranks a stub's function, which outranks a program with
/// an exception, whatever the field counts.
fn tier(p: &Pattern) -> u8 {
    if p.frame.is_some() || p.rva.is_some() {
        4
    } else if p.module.is_some() {
        3
    } else if p.exception.as_deref() == Some("stub") && p.detail.is_some() {
        2
    } else {
        1
    }
}

fn specificity(p: &Pattern) -> usize {
    [
        p.kind.is_some(),
        p.exception.is_some(),
        p.detail.is_some(),
        p.module.is_some(),
        p.rva.is_some(),
        p.frame.is_some(),
        p.program.is_some(),
    ]
    .iter()
    .filter(|b| **b)
    .count()
}

impl Table {
    /// Parse a table: Err for text that is too large, not JSON, or of an unknown format; rows that
    /// do not parse or validate are skipped (see the module docs).
    pub fn parse(text: &str) -> Result<Table, String> {
        if text.len() > MAX_KNOWN_BYTES {
            return Err(format!("larger than {MAX_KNOWN_BYTES} bytes"));
        }
        let f: FileIn = serde_json::from_str(text).map_err(|e| format!("not a table: {e}"))?;
        if f.format != KNOWN_FORMAT {
            return Err(format!(
                "format {} (this build reads {KNOWN_FORMAT})",
                f.format
            ));
        }
        let mut t = Table::default();
        for (index, row) in f.issues.into_iter().enumerate() {
            let id = row.get("id").and_then(Value::as_str).map(|s| {
                let mut s = s.to_string();
                s.truncate(MAX_ID);
                s
            });
            let skip = |reason: String| SkippedRow {
                index,
                id: id.clone(),
                reason,
            };
            if t.issues.len() == MAX_ISSUES {
                t.skipped.push(skip(format!("more than {MAX_ISSUES} rows")));
                continue;
            }
            match serde_json::from_value::<Issue>(row) {
                Err(e) => t.skipped.push(skip(format!("does not parse: {e}"))),
                Ok(i) => match invalid(&i) {
                    Some(r) => t.skipped.push(skip(r)),
                    None if t.issues.iter().any(|o| o.id == i.id) => {
                        t.skipped.push(skip("duplicate id".into()))
                    }
                    None => t.issues.push(i),
                },
            }
        }
        Ok(t)
    }

    /// The table built into this binary (empty if it does not parse; a test keeps it parsing).
    pub fn bundled() -> &'static Table {
        static T: std::sync::OnceLock<Table> = std::sync::OnceLock::new();
        T.get_or_init(|| Table::parse(BUNDLED).unwrap_or_default())
    }

    /// The row that best matches a signature: the highest tier ([tier]), then most fields, then the
    /// narrowest RVA range, then the lowest id.
    pub fn best(&self, s: &Signature) -> Option<&Issue> {
        self.issues
            .iter()
            .filter(|i| matches(&i.pattern, s))
            .min_by(|a, b| {
                let width = |i: &Issue| {
                    i.pattern
                        .rva
                        .map_or(u64::MAX, |[lo, hi]| hi.saturating_sub(lo))
                };
                tier(&b.pattern)
                    .cmp(&tier(&a.pattern))
                    .then(specificity(&b.pattern).cmp(&specificity(&a.pattern)))
                    .then(width(a).cmp(&width(b)))
                    .then(a.id.cmp(&b.id))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(text: &str) -> Signature {
        vmmate_crashsig::parse(text).expect("a signature")
    }

    const UPLAY: &str = "vmmate crash report\nProcess: 0420 C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\UplayWebCore.exe\nRun: -\nUnhandled exception: illegal instruction in wow64 32-bit code (0x68123450).\nBacktrace:\n=>0 0x68123450 in libcef (+0x123450) (0x0019f200)\n  1 0x68120180 in libcef (+0x120180) (0x0019f280)\n";

    fn rufus(program: &str, fault: &str) -> String {
        format!(
            "vmmate crash report\nProcess: 0120 C:\\x\\{program}\nRun: -\nUnhandled exception: page fault on read access to {fault} in 32-bit code (0x0045a1b3).\nBacktrace:\n=>0 0x0045a1b3 in rufus (+0x5a1b3) (0x0061fe20)\n"
        )
    }

    fn table(rows: &str) -> Table {
        Table::parse(&format!("{{\"format\": 1, \"issues\": [{rows}]}}")).unwrap()
    }

    #[test]
    fn the_bundled_table_parses_whole_and_is_internal_only() {
        let t = Table::bundled();
        assert!(t.skipped.is_empty(), "{:?}", t.skipped);
        assert_eq!(t.issues.len(), 7);
        assert!(
            t.issues.iter().all(|i| i.internal && i.profile.is_none()),
            "no user-facing rows until we add them"
        );
        let ki1 = t.issues.iter().find(|i| i.id == "KI-0001").unwrap();
        let rva = ki1.pattern.rva.unwrap()[0];
        let pc = 0x6800_0000u64 + rva;
        let report = format!(
            "vmmate crash report\nProcess: 0420 C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\UplayWebCore.exe\nRun: -\nUnhandled exception: illegal instruction in wow64 32-bit code ({pc:#010x}).\nBacktrace:\n=>0 {pc:#010x} in libcef (+{rva:#x}) (0x0019f200)\n"
        );
        assert_eq!(t.best(&sig(&report)).unwrap().id, "KI-0001");
        assert_eq!(
            t.best(&sig(&rufus("rufus-4.5.exe", "0x00000002")))
                .unwrap()
                .id,
            "KI-0002"
        );
        assert_eq!(t.best(&sig(&rufus("rufus-4.5.exe", "0x0dead000"))), None);
        assert_eq!(t.best(&sig(&rufus("other.exe", "0x00000002"))), None);
    }

    #[test]
    fn the_most_specific_row_wins() {
        let t = table(
            r#"{"id": "B", "match": {"module": "libcef"}, "note": "wide"},
               {"id": "C", "match": {"module": "libcef", "rva": [0, 4294967295]}, "note": "any rva"},
               {"id": "D", "match": {"module": "libcef", "rva": ["0x123450", "0x123455"]}, "note": "narrow"},
               {"id": "A", "match": {"module": "libcef", "rva": ["0x123400", "0x123600"]}, "note": "wider"},
               {"id": "E", "match": {"module": "libcef", "frame": "libcef+0x120180", "exception": "illegal_instruction"}, "note": "frames"}"#,
        );
        assert!(t.skipped.is_empty(), "{:?}", t.skipped);
        let s = sig(UPLAY);
        // E: three fields; then D over A over C on width at two fields
        assert_eq!(t.best(&s).unwrap().id, "E");
        let t2 = Table {
            issues: t.issues.iter().filter(|i| i.id != "E").cloned().collect(),
            skipped: vec![],
        };
        assert_eq!(t2.best(&s).unwrap().id, "D");
        // equal specificity and width: the lowest id
        let t3 = table(
            r#"{"id": "Z", "match": {"module": "libcef"}, "note": "z"},
               {"id": "Y", "match": {"module": "libcef"}, "note": "y"}"#,
        );
        assert_eq!(t3.best(&s).unwrap().id, "Y");
        // a program row with more fields never beats a row naming the code
        let t4 = table(
            r#"{"id": "P", "match": {"kind": "windows", "exception": "illegal_instruction", "program": "uplaywebcore.exe"}, "note": "program"},
               {"id": "R", "match": {"module": "libcef", "rva": ["0x123450", "0x123450"]}, "note": "code"}"#,
        );
        assert_eq!(t4.best(&s).unwrap().id, "R");
    }

    #[test]
    fn broad_and_malformed_rows_are_skipped_and_the_rest_loads() {
        let t = table(
            r#"{"id": "ok", "match": {"module": "libcef"}, "note": "fine", "profile": {"key": "graphics.d3d11", "value": "wine"}},
               {"id": "p1", "match": {"program": "x.exe"}, "note": "every crash of a program"},
               {"id": "p2", "match": {"exception": "access_violation"}, "note": "every AV"},
               {"id": "p3", "match": {"kind": "windows"}, "note": "everything"},
               {"id": "u1", "match": {"module": "libcef"}, "note": "x", "action": "rm -rf"},
               {"id": "u2", "match": {"module": "libcef", "future": 1}, "note": "x"},
               {"id": "m1", "match": {"module": "LibCef.DLL"}, "note": "not normalised"},
               {"id": "r1", "match": {"rva": [1, 2]}, "note": "rva without module"},
               {"id": "r2", "match": {"module": "a", "rva": [3, 2]}, "note": "backwards"},
               {"id": "r3", "match": {"module": "a", "rva": ["12", "0x"]}, "note": "not hex"},
               {"id": "k1", "match": {"kind": "linux", "module": "a"}, "note": "kind"},
               {"id": "s1", "match": {"module": "a"}, "note": "x", "profile": {"key": "graphics.d3d11", "value": "vulkan"}},
               {"id": "s2", "match": {"module": "a"}, "note": "x", "profile": {"key": "graphics.d3d_a8", "value": "r8"}},
               {"id": "s3", "match": {"module": "a"}, "note": "x", "profile": {"key": "env", "value": "X=1"}},
               {"id": "s4", "match": {"module": "a"}, "note": "x", "profile": {"key": "switches", "value": "cpu_count:999"}},
               {"id": "s5", "match": {"module": "a"}, "note": "x", "profile": {"key": "graphics.upscale_scale", "value": "20"}},
               {"id": "bad id!", "match": {"module": "a"}, "note": "x"},
               {"id": "n1", "match": {"module": "a"}, "note": ""},
               {"id": "ok", "match": {"module": "b"}, "note": "duplicate"},
               {"id": "st", "match": {"exception": "stub", "detail": "msvcp140.dll.?foo"}, "note": "a stub names it"},
               {"id": "pe", "match": {"exception": "delphi", "program": "treesize*"}, "note": "program with exception"},
               "not an object""#,
        );
        let ok: Vec<&str> = t.issues.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ok, vec!["ok", "st", "pe"]);
        assert_eq!(t.skipped.len(), 19, "{:#?}", t.skipped);
        assert!(
            t.skipped
                .iter()
                .any(|s| s.id.as_deref() == Some("u1") && s.reason.contains("does not parse"))
        );
        assert!(
            t.skipped
                .iter()
                .any(|s| s.id.as_deref() == Some("ok") && s.reason == "duplicate id")
        );
        assert!(t.skipped.iter().any(|s| s.id.is_none()));
    }

    #[test]
    fn unknown_format_too_large_or_not_json_refuses_the_file() {
        assert!(Table::parse(r#"{"format": 2, "issues": []}"#).is_err());
        assert!(Table::parse(r#"{"format": 1, "issues": [], "more": 1}"#).is_err());
        assert!(Table::parse("[]").is_err());
        assert!(Table::parse(&" ".repeat(MAX_KNOWN_BYTES + 1)).is_err());
        assert_eq!(Table::parse(r#"{"format": 1}"#).unwrap(), Table::default());
    }

    #[test]
    fn suggestions_follow_the_profile_reader() {
        let ok = |k: &str, v: &str| {
            suggestion_ok(&Suggestion {
                key: k.into(),
                value: v.into(),
            })
        };
        assert!(ok("graphics.d3d11", "wine"));
        assert!(ok("graphics.d3d12", "none"));
        assert!(ok("graphics.d3d_ec", "false"));
        assert!(ok("graphics.upscale", "spatial"));
        assert!(ok("graphics.upscale_scale", "67"));
        assert!(ok("graphics.present_filter", "nearest"));
        assert!(ok("switches", "windows_version:win7"));
        assert!(ok("switches", "cpu_count:4"));
        assert!(!ok("graphics.d3d11", "true"));
        assert!(!ok("graphics.upscale_scale", "100"));
        assert!(!ok("graphics.d3d_a8", "r8"));
        assert!(!ok("graphics.nope", "x"));
        assert!(!ok("switches", "rm"));
        assert!(!ok("args.append", "-x"));
    }

    #[test]
    fn rva_ranges_frames_and_programs_match_exactly() {
        let t = table(
            r#"{"id": "f", "match": {"frame": "libcef+0x120180"}, "note": "frame"},
               {"id": "g", "match": {"frame": "libcef+0x120181"}, "note": "other frame"},
               {"id": "h", "match": {"module": "libcef", "rva": [0, 16]}, "note": "low"},
               {"id": "p", "match": {"exception": "illegal_instruction", "program": "UPLAYWEBCORE.EXE"}, "note": "program"}"#,
        );
        let s = sig(UPLAY);
        let hits: Vec<&str> = t
            .issues
            .iter()
            .filter(|i| matches(&i.pattern, &s))
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(hits, vec!["f", "p"]);
    }
}
