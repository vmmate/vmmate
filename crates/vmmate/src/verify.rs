//! The sectioned settings file (`.vmset`) verifier: what makes a recipe's output safe to
//! put next to the user's file.
//!
//! A run makes two close-writes from the same original copy: a control (open + close, no
//! edit) and the edited one. Before anything leaves the run:
//! - **Fingerprint:** the original must match a fingerprint the byte map was checked on
//!   (format version, model, schema hash, section layout); unknown → refuse.
//! - **Rule 1, open/close neutrality:** the control close is byte-identical to the original;
//!   any difference fails the run.
//! - **Rule 2, edit locality:** every bit that differs between control and edited lies in the
//!   target's mask or a declared dependent's mask; the target holds the requested value; each
//!   dependent holds the value its relation expects.
//!
//! Egress writes exactly the buffer that was verified (one read, `create_new`), and only if
//! the user's original still has the sha256 it had at ingress.
//!
//! Container layout (all integers little-endian): 8-byte magic `VMMSET\0\x01`, followed by
//! one or more uniquely named sections until end of file. Each section has an 8-byte
//! zero-padded ASCII alphanumeric name, a u32 payload length, the payload bytes, and a u32
//! FNV-1a 32 checksum over the name, length and payload.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::util::sha256_hex;

/// Largest settings file accepted anywhere in the verifier.
pub const MAX_FILE_BYTES: u64 = 1 << 20;
const MAGIC: &[u8] = b"VMMSET\0\x01";
const HEADER: &str = "HEADER";
const SCHEMA: &str = "SCHEMA";

/// A verifier refusal. `kind()` is the machine-readable name (run.json, MCP results).
#[derive(Debug, PartialEq, Eq)]
pub enum VerifyError {
    /// Not a valid sectioned settings file, or its headers/checksums don't hold.
    Parse(String),
    /// No recipe fingerprint matches: the map was never checked on this file kind.
    UnknownDevice(String),
    /// The recipe has no such field.
    UnknownField(String),
    /// The requested value is outside the field's range.
    OutOfRange {
        field: String,
        value: i64,
        min: i64,
        max: i64,
    },
    /// Rule 1: the control close differs from the original in this many bytes.
    OpenCloseChanged {
        bytes: usize,
        first_offset: usize,
    },
    /// Rule 2: a bit outside the target and its dependents changed.
    StrayChange {
        offset: usize,
        section: String,
        section_offset: usize,
        xor: u8,
    },
    /// Rule 2: the edited file does not hold the requested value.
    TargetMismatch {
        field: String,
        expected: u64,
        found: u64,
    },
    /// Rule 2: a dependent does not hold the value its relation expects.
    DependentMismatch {
        name: String,
        expected: u64,
        found: u64,
    },
    /// C3: the user's original changed between ingress and egress.
    StaleOriginal,
    /// 3C: a session file VMMate wrote no longer has the sha256 it wrote.
    SessionChanged,
    /// Egress never overwrites.
    Exists(PathBuf),
    Io(String),
}

impl VerifyError {
    pub fn kind(&self) -> &'static str {
        match self {
            VerifyError::Parse(_) => "parse_error",
            VerifyError::UnknownDevice(_) => "unknown_device",
            VerifyError::UnknownField(_) | VerifyError::OutOfRange { .. } => "invalid_argument",
            VerifyError::OpenCloseChanged { .. } => "rule1_failed",
            VerifyError::StrayChange { .. }
            | VerifyError::TargetMismatch { .. }
            | VerifyError::DependentMismatch { .. } => "rule2_failed",
            VerifyError::StaleOriginal => "stale_original",
            VerifyError::SessionChanged => "session_changed",
            VerifyError::Exists(_) => "exists",
            VerifyError::Io(_) => "io",
        }
    }
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VerifyError::Parse(m) => write!(f, "this is not a valid settings file: {m}"),
            VerifyError::UnknownDevice(m) => {
                write!(
                    f,
                    "this recipe hasn't been checked for this kind of file ({m})"
                )
            }
            VerifyError::UnknownField(n) => write!(f, "the recipe has no setting {n:?}"),
            VerifyError::OutOfRange {
                field,
                value,
                min,
                max,
            } => {
                write!(f, "{field}: {value} is outside {min}..={max}")
            }
            VerifyError::OpenCloseChanged {
                bytes,
                first_offset,
            } => write!(
                f,
                "the app would change {bytes} bytes of this file just by opening and closing it (first at {first_offset:#x}); refusing"
            ),
            VerifyError::StrayChange {
                offset,
                section,
                section_offset,
                xor,
            } => write!(
                f,
                "the app changed more than expected: {section}+{section_offset:#x} (file {offset:#x}, bits {xor:#010b})"
            ),
            VerifyError::TargetMismatch {
                field,
                expected,
                found,
            } => {
                write!(
                    f,
                    "{field} reads {found} after the change, expected {expected}"
                )
            }
            VerifyError::DependentMismatch {
                name,
                expected,
                found,
            } => {
                write!(f, "{name} is {found}, expected {expected}")
            }
            VerifyError::StaleOriginal => {
                write!(f, "your original changed during the run; run again")
            }
            VerifyError::SessionChanged => write!(
                f,
                "the session's verified copy was changed outside VMMate; nothing replaced, start a new session"
            ),
            VerifyError::Exists(p) => {
                write!(f, "{} already exists; nothing overwritten", p.display())
            }
            VerifyError::Io(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for VerifyError {}

impl From<crate::error::Error> for VerifyError {
    fn from(e: crate::error::Error) -> Self {
        VerifyError::Io(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, VerifyError>;

// ---- recipe map ([[fingerprints]] and [fields.*]) ----

/// The part of a recipe the verifier reads.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FileMap {
    pub fingerprints: Vec<Fingerprint>,
    pub fields: BTreeMap<String, Field>,
}

/// What a byte map applies to. `sections` are `"<name>:<start>-<end>"` (hex offsets).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Fingerprint {
    #[serde(default)]
    pub device: String,
    pub format_version: String,
    pub model: u32,
    pub schema_sha256: String,
    pub sections: Vec<String>,
}

impl Fingerprint {
    fn same_file_kind(&self, other: &Fingerprint) -> bool {
        self.format_version == other.format_version
            && self.model == other.model
            && self.schema_sha256 == other.schema_sha256
            && self.sections == other.sections
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    U16,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub label: String,
    #[serde(rename = "type")]
    pub ty: FieldType,
    pub unit: String,
    pub min: i64,
    pub max: i64,
    pub map: Location,
    #[serde(default)]
    pub dependents: Vec<Dependent>,
}

/// `width` little-endian bytes at `offset` from the section's first byte; only `mask` bits.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub section: String,
    pub offset: u32,
    pub width: u8,
    pub mask: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    /// The section's checksum: FNV-1a 32 over name, length and payload.
    SectionChecksum,
    /// 0 when the target is set to 0, otherwise unchanged from the control.
    ZeroWhenTargetZero,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Dependent {
    pub name: String,
    #[serde(default)]
    pub gui_label: Option<String>,
    pub section: String,
    pub offset: u32,
    pub width: u8,
    pub mask: u64,
    pub relation: Relation,
}

impl Dependent {
    fn location(&self) -> Location {
        Location {
            section: self.section.clone(),
            offset: self.offset,
            width: self.width,
            mask: self.mask,
        }
    }
}

// ---- section headers ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    /// First byte (the 8-byte name) and one past the checksum, as file offsets.
    pub start: usize,
    pub end: usize,
    /// First payload byte.
    pub payload: usize,
}

fn u16_at(b: &[u8], o: usize) -> Option<usize> {
    let end = o.checked_add(2)?;
    Some(u16::from_le_bytes(b.get(o..end)?.try_into().ok()?) as usize)
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    let end = o.checked_add(4)?;
    Some(u32::from_le_bytes(b.get(o..end)?.try_into().ok()?))
}

/// Walk the section headers; every byte must belong to the magic or exactly one section,
/// names must be unique and every checksum must hold.
pub fn sections(b: &[u8]) -> Result<Vec<Section>> {
    let bad = |m: String| VerifyError::Parse(m);
    if b.len() as u64 > MAX_FILE_BYTES {
        return Err(bad(format!("{} bytes (cap {MAX_FILE_BYTES})", b.len())));
    }
    if b.get(0..MAGIC.len()) != Some(MAGIC) {
        return Err(bad("missing file header".into()));
    }
    let mut o = MAGIC.len();
    let mut out: Vec<Section> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    while o < b.len() {
        let name_end = o
            .checked_add(8)
            .ok_or_else(|| bad(format!("truncated section header at {o:#x}")))?;
        let raw_name = b
            .get(o..name_end)
            .ok_or_else(|| bad(format!("truncated section header at {o:#x}")))?;
        let payload = name_end
            .checked_add(4)
            .ok_or_else(|| bad(format!("truncated section length at {o:#x}")))?;
        let plen = u32_at(b, name_end)
            .ok_or_else(|| bad(format!("truncated section length at {o:#x}")))?;
        let plen = usize::try_from(plen)
            .map_err(|_| bad(format!("section length overflows at {o:#x}")))?;
        let end = payload
            .checked_add(plen)
            .and_then(|x| x.checked_add(4))
            .ok_or_else(|| bad(format!("section length overflows at {o:#x}")))?;
        let pad = raw_name.iter().position(|&c| c == 0).unwrap_or(8);
        if pad == 0
            || !raw_name[..pad].iter().all(u8::is_ascii_alphanumeric)
            || !raw_name[pad..].iter().all(|&c| c == 0)
        {
            return Err(bad(format!("bad section name at {o:#x}")));
        }
        if end > b.len() {
            return Err(bad(format!(
                "section at {o:#x} ends at {end:#x} (file {:#x})",
                b.len()
            )));
        }
        let name = String::from_utf8_lossy(&raw_name[..pad]).into_owned();
        if !seen.insert(name.clone()) {
            return Err(bad(format!("duplicate section {name}")));
        }
        let s = Section {
            name,
            start: o,
            end,
            payload,
        };
        let stored =
            u32_at(b, end - 4).ok_or_else(|| bad(format!("truncated checksum for {}", s.name)))?;
        if section_checksum(b, &s) != stored {
            return Err(bad(format!("{} checksum does not match", s.name)));
        }
        out.push(s);
        o = end;
    }
    if out.is_empty() {
        return Err(bad("no sections".into()));
    }
    Ok(out)
}

/// FNV-1a 32 checksum over the section's name (8 bytes), length (4 bytes) and payload.
pub fn section_checksum(b: &[u8], s: &Section) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &byte in b.get(s.start..s.end.saturating_sub(4)).unwrap_or(&[]) {
        h ^= u32::from(byte);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn section<'a>(secs: &'a [Section], name: &str) -> Result<&'a Section> {
    secs.iter()
        .find(|s| s.name == name)
        .ok_or_else(|| VerifyError::Parse(format!("no {name} section")))
}

/// Read a file's fingerprint (format version, model, schema hash, layout).
pub fn fingerprint(b: &[u8]) -> Result<Fingerprint> {
    let secs = sections(b)?;
    let header = section(&secs, HEADER)?;
    let p = header.payload;
    let payload_end = header.end - 4;
    let vlen = u16_at(b, p)
        .filter(|_| p.checked_add(2).is_some_and(|e| e <= payload_end))
        .ok_or_else(|| VerifyError::Parse("short HEADER".into()))?;
    let v_start = p + 2;
    let v_end = v_start
        .checked_add(vlen)
        .filter(|&e| e <= payload_end)
        .ok_or_else(|| VerifyError::Parse("short HEADER version".into()))?;
    let version = &b[v_start..v_end];
    let model = u32_at(b, v_end)
        .filter(|_| v_end.checked_add(4).is_some_and(|e| e <= payload_end))
        .ok_or_else(|| VerifyError::Parse("short HEADER model".into()))?;
    let schema = section(&secs, SCHEMA)?;
    Ok(Fingerprint {
        device: String::new(),
        format_version: String::from_utf8_lossy(version).into_owned(),
        model,
        schema_sha256: sha256_hex(&b[schema.start..schema.end]),
        sections: secs
            .iter()
            .map(|s| format!("{}:{:#x}-{:#x}", s.name, s.start, s.end))
            .collect(),
    })
}

/// The recipe fingerprint this file matches, or `UnknownDevice`.
pub fn check_fingerprint<'a>(map: &'a FileMap, b: &[u8]) -> Result<&'a Fingerprint> {
    let fp = fingerprint(b)?;
    map.fingerprints
        .iter()
        .find(|known| known.same_file_kind(&fp))
        .ok_or_else(|| {
            let prefix = fp.schema_sha256.get(..12).unwrap_or(&fp.schema_sha256);
            VerifyError::UnknownDevice(format!(
                "format {}, model {}, schema {prefix}",
                fp.format_version, fp.model
            ))
        })
}

// ---- rules ----

/// Rule 1: the control close must be byte-identical to the original.
pub fn rule1(original: &[u8], control: &[u8]) -> Result<()> {
    let differing = original
        .iter()
        .zip(control)
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(i, _)| i);
    let first = differing.clone().next();
    let count = differing.count() + original.len().abs_diff(control.len());
    if count == 0 {
        return Ok(());
    }
    Err(VerifyError::OpenCloseChanged {
        bytes: count,
        first_offset: first.unwrap_or(original.len().min(control.len())),
    })
}

/// A file offset range plus mask bytes for a location.
fn resolve(secs: &[Section], loc: &Location) -> Result<(usize, Vec<u8>)> {
    let s = section(secs, &loc.section)?;
    let w = loc.width as usize;
    let at = s.start.checked_add(loc.offset as usize);
    let end = at.and_then(|a| a.checked_add(w));
    let Some(at) = at.filter(|_| w > 0 && w <= 8 && end.is_some_and(|e| e <= s.end)) else {
        return Err(VerifyError::Parse(format!(
            "map location {}+{:#x} (width {w}) is outside the section",
            loc.section, loc.offset
        )));
    };
    Ok((at, loc.mask.to_le_bytes()[..w].to_vec()))
}

fn read_loc(b: &[u8], at: usize, mask: &[u8]) -> u64 {
    let mut v = [0u8; 8];
    for (i, m) in mask.iter().enumerate() {
        v[i] = b[at + i] & m;
    }
    u64::from_le_bytes(v)
}

/// One labelled side effect ("also changed by the app: …").
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DependentChange {
    pub name: String,
    pub gui_label: Option<String>,
    pub old: u64,
    pub new: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub field: String,
    pub label: String,
    pub unit: String,
    pub old: u64,
    pub new: u64,
    /// Declared dependents that changed (each matched its relation).
    pub dependents: Vec<DependentChange>,
    pub bytes_changed: usize,
    pub rule1: &'static str,
    pub rule2: &'static str,
    pub fingerprint: String,
}

/// Rule 2: edit locality between the control and the edited close, per bit.
pub fn rule2(
    map: &FileMap,
    field: &str,
    value: i64,
    control: &[u8],
    edited: &[u8],
) -> Result<Report> {
    let f = map
        .fields
        .get(field)
        .ok_or_else(|| VerifyError::UnknownField(field.into()))?;
    check_range(field, f, value)?;
    let fp = check_fingerprint(map, control)?;
    if !check_fingerprint(map, edited)?.same_file_kind(fp) {
        return Err(VerifyError::UnknownDevice(
            "the edited file's layout changed".into(),
        ));
    }
    let secs = sections(control)?;
    let (t_at, t_mask) = resolve(&secs, &f.map)?;
    let deps = f
        .dependents
        .iter()
        .map(|d| resolve(&secs, &d.location()).map(|(at, mask)| (d, at, mask)))
        .collect::<Result<Vec<_>>>()?;
    let mut allowed = vec![0u8; control.len()];
    for (at, mask) in std::iter::once((t_at, &t_mask)).chain(deps.iter().map(|(_, a, m)| (*a, m))) {
        for (i, m) in mask.iter().enumerate() {
            allowed[at + i] |= m;
        }
    }
    let mut bytes_changed = 0;
    for (i, (c, e)) in control.iter().zip(edited).enumerate() {
        let x = c ^ e;
        if x != 0 {
            bytes_changed += 1;
        }
        if x & !allowed[i] != 0 {
            let s = secs.iter().find(|s| (s.start..s.end).contains(&i));
            return Err(VerifyError::StrayChange {
                offset: i,
                section: s.map_or("header".into(), |s| s.name.clone()),
                section_offset: s.map_or(i, |s| i - s.start),
                xor: x & !allowed[i],
            });
        }
    }
    let old = read_loc(control, t_at, &t_mask);
    let new = read_loc(edited, t_at, &t_mask);
    if new != value as u64 {
        return Err(VerifyError::TargetMismatch {
            field: field.into(),
            expected: value as u64,
            found: new,
        });
    }
    let edited_secs = sections(edited)?;
    let mut changes = Vec::new();
    for (d, at, mask) in deps {
        let before = read_loc(control, at, &mask);
        let after = read_loc(edited, at, &mask);
        let expected = match d.relation {
            Relation::SectionChecksum => {
                u64::from(section_checksum(edited, section(&edited_secs, &d.section)?)) & d.mask
            }
            Relation::ZeroWhenTargetZero if value == 0 => 0,
            Relation::ZeroWhenTargetZero => before,
        };
        if after != expected {
            return Err(VerifyError::DependentMismatch {
                name: d.name.clone(),
                expected,
                found: after,
            });
        }
        if after != before {
            changes.push(DependentChange {
                name: d.name.clone(),
                gui_label: d.gui_label.clone(),
                old: before,
                new: after,
            });
        }
    }
    Ok(Report {
        field: field.into(),
        label: f.label.clone(),
        unit: f.unit.clone(),
        old,
        new,
        dependents: changes,
        bytes_changed,
        rule1: "pass",
        rule2: "pass",
        fingerprint: if fp.device.is_empty() {
            format!("format {} model {}", fp.format_version, fp.model)
        } else {
            fp.device.clone()
        },
    })
}

/// The field exists and `value` fits its type and range: checked before anything runs.
pub fn check_value(map: &FileMap, field: &str, value: i64) -> Result<()> {
    let f = map
        .fields
        .get(field)
        .ok_or_else(|| VerifyError::UnknownField(field.into()))?;
    check_range(field, f, value)
}

/// The value a field holds in a file, through the byte map (after the fingerprint check).
pub fn read_field(map: &FileMap, field: &str, b: &[u8]) -> Result<u64> {
    let f = map
        .fields
        .get(field)
        .ok_or_else(|| VerifyError::UnknownField(field.into()))?;
    check_fingerprint(map, b)?;
    let secs = sections(b)?;
    let (at, mask) = resolve(&secs, &f.map)?;
    Ok(read_loc(b, at, &mask))
}

/// `u16 length + ASCII` at `offset` from the start of `section`, or None.
pub fn read_u16_len_ascii(b: &[u8], section_name: &str, offset: u32) -> Option<String> {
    let secs = sections(b).ok()?;
    let s = section(&secs, section_name).ok()?;
    let at = s.start.checked_add(offset as usize)?;
    let n = u16_at(b, at)?;
    let start = at.checked_add(2)?;
    let end = start.checked_add(n)?;
    let text = b.get(start..end).filter(|_| end <= s.end - 4)?;
    (n > 0 && text.iter().all(|c| c.is_ascii_graphic()))
        .then(|| String::from_utf8_lossy(text).into_owned())
}

fn check_range(field: &str, f: &Field, value: i64) -> Result<()> {
    let ty_max = match f.ty {
        FieldType::U16 => i64::from(u16::MAX),
    };
    if value < f.min.max(0) || value > f.max.min(ty_max) {
        return Err(VerifyError::OutOfRange {
            field: field.into(),
            value,
            min: f.min,
            max: f.max,
        });
    }
    Ok(())
}

/// The edited close's bytes after every check passed. Only `verify` makes one, so egress
/// can only write bytes that were verified.
#[derive(Debug)]
pub struct Verified {
    bytes: Vec<u8>,
    sha256: String,
    report: Report,
}

impl Verified {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
    pub fn report(&self) -> &Report {
        &self.report
    }
}

/// All checks, in order: fingerprint of the original, Rule 1, Rule 2. `edited` is the one
/// buffer read from the guest (`read_output`); it is moved into the result unchanged.
pub fn verify(
    map: &FileMap,
    field: &str,
    value: i64,
    original: &[u8],
    control: &[u8],
    edited: Vec<u8>,
) -> Result<Verified> {
    if let Some(f) = map.fields.get(field) {
        check_range(field, f, value)?;
    }
    check_fingerprint(map, original)?;
    rule1(original, control)?;
    let report = rule2(map, field, value, control, &edited)?;
    Ok(Verified {
        sha256: sha256_hex(&edited),
        bytes: edited,
        report,
    })
}

// ---- ingress / egress (D6, C3) ----

/// The user's original as read at the start of a run.
#[derive(Debug)]
pub struct Ingress {
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: Vec<u8>,
    /// (device, inode) of the file read and of its folder: the verified copy goes into that
    /// same folder, and the original is re-read there (never through a path swapped since).
    pub file_id: (u64, u64),
    pub dir_id: (u64, u64),
}

/// <sys/fcntl.h> O_NOFOLLOW_ANY (macOS 11): no symbolic link in any component of the path.
const O_NOFOLLOW_ANY: i32 = 0x2000_0000;

fn id_of(f: &std::fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = f.metadata()?;
    Ok((m.dev(), m.ino()))
}

/// The folder `path` is in, opened without following any link, with its identity.
fn open_dir_of(path: &Path) -> Result<(std::fs::File, (u64, u64))> {
    let dir = path
        .parent()
        .ok_or_else(|| VerifyError::Io(format!("{} has no folder", path.display())))?;
    let d = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | O_NOFOLLOW_ANY)
        .open(dir)
        .map_err(|e| VerifyError::Io(format!("open {}: {e}", dir.display())))?;
    let id = id_of(&d).map_err(|e| VerifyError::Io(format!("stat {}: {e}", dir.display())))?;
    Ok((d, id))
}

fn read_capped_from(f: std::fs::File, path: &Path) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    f.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| VerifyError::Io(format!("read {}: {e}", path.display())))?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return Err(VerifyError::Parse(format!(
            "{} is larger than {MAX_FILE_BYTES} bytes",
            path.display()
        )));
    }
    Ok(buf)
}

/// Read the user's original once (symlinks resolved first, then O_NOFOLLOW) and hash it.
pub fn ingress(original: &Path) -> Result<Ingress> {
    let path = std::fs::canonicalize(original)
        .map_err(|e| VerifyError::Io(format!("{}: {e}", original.display())))?;
    // The folder first (the canonical path, no link in any component), then the file through
    // it: one chain of descriptors, so dir_id is the folder the file was read from.
    let (dir, dir_id) = open_dir_of(&path)?;
    let f = open_in(&dir, &path)?;
    let file_id =
        id_of(&f).map_err(|e| VerifyError::Io(format!("stat {}: {e}", path.display())))?;
    let bytes = read_capped_from(f, &path)?;
    Ok(Ingress {
        sha256: sha256_hex(&bytes),
        path,
        bytes,
        file_id,
        dir_id,
    })
}

/// The original's folder again, checked to be the one ingress read from.
fn same_dir(ingress: &Ingress) -> Result<std::fs::File> {
    let (d, id) = open_dir_of(&ingress.path)?;
    if id != ingress.dir_id {
        return Err(VerifyError::StaleOriginal);
    }
    Ok(d)
}

fn c_name(path: &Path) -> Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    let n = path
        .file_name()
        .ok_or_else(|| VerifyError::Io(format!("{} has no file name", path.display())))?;
    std::ffi::CString::new(n.as_bytes()).map_err(|_| VerifyError::Io("NUL in a file name".into()))
}

/// `path`'s file opened for reading through its folder's descriptor (no link followed).
fn open_in(dir: &std::fs::File, path: &Path) -> Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let n = c_name(path)?;
    // SAFETY: dir is an open directory; n is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            n.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return Err(VerifyError::Io(format!("open {}: {e}", path.display())));
    }
    // SAFETY: just opened, owned here.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// A new file `name` in the folder `dir` (O_EXCL, no link followed).
fn create_in(dir: &std::fs::File, name: &std::ffi::CStr) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: dir is an open directory; name is NUL-terminated; the mode is the variadic int.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: just opened, owned here.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

fn unlink_in(dir: &std::fs::File, name: &std::ffi::CStr) {
    use std::os::fd::AsRawFd;
    // SAFETY: dir is an open directory; name is NUL-terminated.
    unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
}

/// The folder ingress read from (checked) and the original re-read through it: still the same
/// file (id) with the same bytes, or StaleOriginal.
fn same_original(ingress: &Ingress) -> Result<std::fs::File> {
    let dir = same_dir(ingress)?;
    let f = open_in(&dir, &ingress.path).map_err(|_| VerifyError::StaleOriginal)?;
    if id_of(&f).ok() != Some(ingress.file_id) {
        return Err(VerifyError::StaleOriginal);
    }
    let now = read_capped_from(f, &ingress.path).map_err(|_| VerifyError::StaleOriginal)?;
    if sha256_hex(&now) != ingress.sha256 {
        return Err(VerifyError::StaleOriginal);
    }
    Ok(dir)
}

/// `dest` must be a file next to the original (compared as canonical folders).
fn next_to_original(ingress: &Ingress, dest: &Path) -> Result<std::ffi::CString> {
    let next_to = dest
        .parent()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .is_some_and(|p| Some(p.as_path()) == ingress.path.parent());
    if !next_to {
        return Err(VerifyError::Io(format!(
            "{} is not next to the original",
            dest.display()
        )));
    }
    c_name(dest)
}

/// Read a close-written file out of the run's guest dir once (O_NOFOLLOW, byte cap). The
/// returned buffer is the one that gets verified and written.
pub fn read_output(guest_path: &Path) -> Result<Vec<u8>> {
    Ok(crate::policy::read_guest_file(guest_path, MAX_FILE_BYTES)?)
}

/// Where a verified copy goes: next to the original, `<stem>.vmmate-<stamp>.<ext>` (or
/// `<stem>.vmmate-<stamp>` when the original has no extension).
pub fn output_path(original: &Path, stamp: &str) -> PathBuf {
    let stem = original
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings".into());
    let name = match original.extension() {
        Some(ext) if !ext.is_empty() => format!(
            "{stem}.{}-{stamp}.{}",
            vmmate_brand::PRODUCT,
            ext.to_string_lossy()
        ),
        _ => format!("{stem}.{}-{stamp}", vmmate_brand::PRODUCT),
    };
    original.with_file_name(name)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Egress {
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: usize,
}

/// Write the verified buffer to `dest` (never overwriting), after re-checking that the
/// original still has its ingress sha256 (C3). Nothing is written on any failure.
pub fn egress(ingress: &Ingress, verified: &Verified, dest: &Path) -> Result<Egress> {
    // still the folder and the file ingress read (a folder swapped since: nothing written);
    // the copy is created through that folder's descriptor, never through a path
    let name = next_to_original(ingress, dest)?;
    let dir = same_original(ingress)?;
    let mut f = create_in(&dir, &name).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => VerifyError::Exists(dest.to_path_buf()),
        _ => VerifyError::Io(format!("create {}: {e}", dest.display())),
    })?;
    let written = f.write_all(&verified.bytes).and_then(|_| f.sync_all());
    if let Err(e) = written {
        drop(f);
        unlink_in(&dir, &name);
        return Err(VerifyError::Io(format!("write {}: {e}", dest.display())));
    }
    Ok(Egress {
        path: dest.to_path_buf(),
        sha256: verified.sha256.clone(),
        bytes: verified.bytes.len(),
    })
}

/// A multi-change session's next step (design 3C): replace the session file `dest`, which
/// VMMate wrote earlier, with the newly verified buffer. Only if the original still has
/// its ingress sha256 (C3) and `dest` still has exactly the sha256 VMMate wrote
/// (`expected_sha256`); written to a temp file in the same directory (create_new), synced,
/// then renamed over `dest` (atomic). Every other path is never overwritten.
pub fn egress_replace(
    original: &Ingress,
    verified: &Verified,
    dest: &Path,
    expected_sha256: &str,
) -> Result<Egress> {
    use std::os::fd::AsRawFd;
    // the session file lives next to the original: everything through that folder's descriptor
    let name = next_to_original(original, dest)?;
    let dir = same_original(original)?;
    let current = open_in(&dir, dest)
        .and_then(|f| read_capped_from(f, dest))
        .map_err(|_| VerifyError::SessionChanged)?;
    if sha256_hex(&current) != expected_sha256 {
        return Err(VerifyError::SessionChanged);
    }
    let tmp = std::ffi::CString::new(format!(
        ".{}.vmmate-tmp-{}",
        name.to_string_lossy(),
        crate::env::new_id()
    ))
    .map_err(|_| VerifyError::Io("NUL in a file name".into()))?;
    let mut f = create_in(&dir, &tmp).map_err(|e| {
        VerifyError::Io(format!(
            "create a temporary next to {}: {e}",
            dest.display()
        ))
    })?;
    let written = f.write_all(&verified.bytes).and_then(|_| f.sync_all());
    drop(f);
    let renamed = written.and_then(|_| {
        // SAFETY: dir is an open directory; both names are NUL-terminated.
        let rc = unsafe {
            libc::renameat(
                dir.as_raw_fd(),
                tmp.as_ptr(),
                dir.as_raw_fd(),
                name.as_ptr(),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    });
    if let Err(e) = renamed {
        unlink_in(&dir, &tmp);
        return Err(VerifyError::Io(format!("replace {}: {e}", dest.display())));
    }
    let _ = dir.sync_all();
    Ok(Egress {
        path: dest.to_path_buf(),
        sha256: verified.sha256.clone(),
        bytes: verified.bytes.len(),
    })
}

#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
pub(crate) use tests::sample;
