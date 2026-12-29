//! Crash signatures (docs/designs/crash-reports.md "Signatures"): the crash
//! reports the controller collects turned into a stable key an agent can group by.
//!
//! [parse] reads one report and returns a [Signature]: the kind of report, the exception, the
//! faulting module and its RVA, and the first frames as module + RVA (or module!symbol). The
//! report shapes, recognised by their first lines:
//!
//! - winedbg's report (engine patch 0195, crash.rs): "vmmate crash report", the
//!   "Unhandled exception:" line, the Backtrace and the Modules table;
//! - the environment host's report of a host crash (hostcrash.rs): "vmmate host crash report";
//! - a .NET unhandled-exception header ("Unhandled exception. T: ..." / "Unhandled Exception: T:"
//!   and its "   at" frames);
//! - a Java hs_err file ("A fatal error has been detected by the Java Runtime Environment");
//! - a madExcept bug report (Delphi: "exception class : E...").
//!
//! Normalisation (Breakpad/Socorro, Sentry, WER buckets): RVAs, never absolute addresses (ASLR);
//! a fault address only as a class (the null page, the faulting pc itself, or other: heap
//! addresses differ run to run); module names in lower case without path and extension; symbols
//! without offset, arguments and source position (a symbol wins over an RVA: it survives app
//! updates); leading raise and dispatch frames (RaiseException, _CxxThrowException, ...) skipped,
//! so the key names the code that threw. An x64 process under the x86 emulator (the report's
//! "x64 view") unwinds by ARM64 rules, so its key uses the faulting frame alone. The program is a
//! field of its own, not part of the key: a crash in a shared DLL groups across programs.
//!
//! A signature is advisory: the guest writes the report and can make it say anything. Nothing
//! acts on it; it groups and suggests. All input is untrusted: no unsafe, no panics, every count
//! and length capped, names reduced to a safe ASCII set. Nothing here reads the environment,
//! writes a file or sends anything anywhere.
#![forbid(unsafe_code)]

use serde::Serialize;

/// Most bytes of a report parsed (crash.rs reads at most 512 KiB of one report).
pub const MAX_INPUT: usize = 1 << 20;
/// Most lines of a report looked at.
pub const MAX_LINES: usize = 20_000;
/// Longest line looked at; a longer one is cut there.
pub const MAX_LINE: usize = 4096;
/// Most frames parsed from a backtrace.
pub const MAX_PARSED_FRAMES: usize = 64;
/// Frames a signature keeps.
pub const MAX_FRAMES: usize = 5;
/// Frames the key uses.
pub const KEY_FRAMES: usize = 3;
/// Most rows of a Modules table kept.
pub const MAX_MODULES: usize = 1024;
/// Longest module name kept.
pub const MAX_MODULE: usize = 64;
/// Longest symbol, exception name or detail kept.
pub const MAX_SYMBOL: usize = 128;
/// Fault addresses below this are in the null page (a null pointer plus a small field offset).
pub const NULL_PAGE: u64 = 0x10000;
/// The id's prefix: a change of the key's format changes it, so old and new ids never mix.
pub const ID_PREFIX: &str = "cs1-";

/// Which report a signature comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// winedbg's report of a Windows exception.
    Windows,
    /// The environment host's report of a host (macOS) crash of an engine process.
    Host,
    /// A .NET unhandled exception.
    Dotnet,
    /// A Java VM fatal error (hs_err).
    Java,
    /// A Delphi exception as madExcept reports it.
    Delphi,
}

impl Kind {
    pub fn text(self) -> &'static str {
        match self {
            Kind::Windows => "windows",
            Kind::Host => "host",
            Kind::Dotnet => "dotnet",
            Kind::Java => "java",
            Kind::Delphi => "delphi",
        }
    }

    /// The kind a text names (the known-issue table's spelling).
    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "windows" => Kind::Windows,
            "host" => Kind::Host,
            "dotnet" => Kind::Dotnet,
            "java" => Kind::Java,
            "delphi" => Kind::Delphi,
            _ => return None,
        })
    }
}

/// One frame: its module (lower case, no extension; "?" when unknown), its RVA in that module
/// when known, and its symbol (no offset, arguments or source position) when the report has one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Frame {
    pub module: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rva: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
}

impl Frame {
    /// The frame in a key: module!symbol, else module+0xRVA, else the module alone.
    pub fn token(&self) -> String {
        match (&self.symbol, self.rva) {
            (Some(s), _) => format!("{}!{s}", self.module),
            (None, Some(r)) if self.module != "?" => format!("{}+{r:#x}", self.module),
            _ => self.module.clone(),
        }
    }
}

/// A crash's signature.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Signature {
    pub kind: Kind,
    /// The exception, normalised: "access_violation", "illegal_instruction", "cxx", "clr",
    /// "delphi", "stub", "0x<code>" for an unknown code, "SIGSEGV" for a host signal, the type
    /// name for .NET and Delphi.
    pub exception: String,
    /// What else identifies it: "read:null" / "write:other" / "execute:pc" for an access
    /// violation, the unimplemented function for a stub, the inner exception type for .NET, the
    /// source file of a Java internal error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The faulting module (the first kept frame's, else the one the faulting address is in).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    /// The faulting address's RVA in "module".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rva: Option<u64>,
    /// The first frames after the skipped raise frames (at most MAX_FRAMES).
    pub frames: Vec<Frame>,
    /// Frames the key uses (KEY_FRAMES, or 1 for an x64 process under the x86 emulator).
    #[serde(skip)]
    key_frames: usize,
    /// The program the report names (lower-case file name), not part of the key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    /// "32", "64" or "wow64" when the report says, not part of the key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl Signature {
    /// The canonical text the id is made from: kind|exception[:detail]|frame;frame;frame.
    pub fn key(&self) -> String {
        let mut k = format!("{}|{}", self.kind.text(), self.exception);
        if let Some(d) = &self.detail {
            k.push(':');
            k.push_str(d);
        }
        k.push('|');
        let frames: Vec<String> = self
            .frames
            .iter()
            .take(self.key_frames)
            .map(Frame::token)
            .collect();
        if frames.is_empty() {
            match (&self.module, self.rva) {
                (Some(m), Some(r)) => k.push_str(&format!("{m}+{r:#x}")),
                (Some(m), None) => k.push_str(m),
                _ => k.push('?'),
            }
        } else {
            k.push_str(&frames.join(";"));
        }
        k
    }

    /// A short stable id of the key: ID_PREFIX and 16 hex digits of its FNV-1a 64 hash. A
    /// grouping id, not a security hash: the guest writes the report anyway, and the known-issue
    /// table matches on the fields, never on the id.
    pub fn id(&self) -> String {
        format!("{ID_PREFIX}{:016x}", fnv1a(self.key().as_bytes()))
    }

    /// The frames' tokens (results show these).
    pub fn frame_tokens(&self) -> Vec<String> {
        self.frames.iter().map(Frame::token).collect()
    }
}

fn fnv1a(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &x in b {
        h ^= x as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The signature of a report, or None when the text is none of the known shapes (or names no
/// exception).
pub fn parse(text: &str) -> Option<Signature> {
    let lines = bounded_lines(text);
    let first: Vec<&str> = lines.iter().take(4).map(|l| l.trim()).collect();
    if first.contains(&"vmmate host crash report") {
        return host(&lines);
    }
    if first.contains(&"vmmate crash report") {
        return windows(&lines);
    }
    if lines
        .iter()
        .take(16)
        .any(|l| l.contains("A fatal error has been detected by the Java Runtime Environment"))
    {
        return java(&lines);
    }
    if let Some(s) = dotnet(&lines) {
        return Some(s);
    }
    if let Some(s) = madexcept(&lines) {
        return Some(s);
    }
    // a winedbg report without vmmate's header (a log, an older engine)
    windows(&lines)
}

fn bounded_lines(text: &str) -> Vec<&str> {
    let mut end = text.len().min(MAX_INPUT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end]
        .lines()
        .take(MAX_LINES)
        .map(|l| {
            let l = l.trim_end_matches('\r');
            let mut e = l.len().min(MAX_LINE);
            while !l.is_char_boundary(e) {
                e -= 1;
            }
            &l[..e]
        })
        .collect()
}

/// A module name as keys hold it: the file name of a path, lower case, without a library
/// extension, only [a-z0-9_.-] (anything else becomes '_'), at most MAX_MODULE bytes; "?" when
/// nothing is left.
pub fn module_name(s: &str) -> String {
    let s = s.trim().trim_matches(['"', '\'', '<', '>']);
    let base = s.rsplit(['\\', '/']).next().unwrap_or(s);
    let mut m: String = base
        .chars()
        .take(MAX_MODULE * 2)
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    for ext in [
        ".dll", ".exe", ".sys", ".drv", ".ocx", ".so", ".dylib", ".bpl",
    ] {
        if m.len() > ext.len() && m.ends_with(ext) {
            m.truncate(m.len() - ext.len());
            break;
        }
    }
    m.truncate(MAX_MODULE);
    if m.is_empty() || m == "unknown" || m.chars().all(|c| c == '_') {
        "?".into()
    } else {
        m
    }
}

/// A program's file name as results hold it (lower case, extension kept).
fn program_name(s: &str) -> Option<String> {
    let s = s.trim();
    let base = s.rsplit(['\\', '/']).next().unwrap_or(s);
    let p: String = base
        .chars()
        .take(MAX_MODULE)
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let p = p.trim().to_string();
    (!p.is_empty() && p != "unknown").then_some(p)
}

/// A symbol as keys hold it: no "+0x" offset, arguments or " [file:line]", only characters of
/// C, C++ (mangled or not), Delphi, .NET and Java names, at most MAX_SYMBOL bytes.
pub fn symbol_name(s: &str) -> Option<String> {
    let mut s = s.trim();
    if let Some(i) = s.find(" [") {
        s = &s[..i];
    }
    if let Some(i) = s.find('(') {
        s = &s[..i];
    }
    if let Some(i) = s.rfind("+0x") {
        s = &s[..i];
    }
    let s = s.trim();
    let out: String = s
        .chars()
        .take(MAX_SYMBOL)
        .map(|c| {
            if c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '_' | '.' | ':' | '@' | '?' | '$' | '<' | '>' | '~' | ',' | '+' | '\u{60}'
                )
            {
                c
            } else {
                '_'
            }
        })
        .collect();
    (!out.is_empty() && !out.chars().all(|c| c == '_')).then_some(out)
}

fn word(s: &str) -> String {
    let w: String = s
        .trim()
        .chars()
        .take(MAX_SYMBOL)
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() { c } else { '_' }
        })
        .collect();
    w.trim_matches('_').to_string()
}

fn hex(s: &str) -> Option<u64> {
    let s = s.trim();
    let s = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    if s.is_empty() || s.len() > 16 {
        return None;
    }
    u64::from_str_radix(s, 16).ok()
}

/// The leading hex number of "s" (after an optional 0x).
fn lead_hex(s: &str) -> Option<u64> {
    let s = s.trim_start();
    let s = s.strip_prefix("0x").unwrap_or(s);
    let n = s.bytes().take_while(u8::is_ascii_hexdigit).count();
    hex(&s[..n])
}

/// Exception codes with a name of their own.
fn code_name(code: u64) -> Option<&'static str> {
    Some(match code {
        0xc000_0005 => "access_violation",
        0xc000_001d => "illegal_instruction",
        0xc000_0096 => "privileged_instruction",
        0xc000_00fd => "stack_overflow",
        0xc000_0094 => "int_divide_by_zero",
        0xc000_0095 => "int_overflow",
        0xc000_008c => "array_bounds",
        0x8000_0003 => "breakpoint",
        0x8000_0004 => "single_step",
        0x8000_0002 => "misalignment",
        0xc000_0409 => "stack_buffer_overrun",
        0xc000_0374 => "heap_corruption",
        0xc000_0417 => "invalid_crt_parameter",
        0xc000_000d => "invalid_parameter",
        0x4000_0015 => "fatal_app_exit",
        0xc000_0420 => "assertion",
        0xe06d_7363 => "cxx",
        0xe043_4352 | 0xe043_4f4d => "clr",
        0x0eed_fade | 0x0eed_face => "delphi",
        _ => return None,
    })
}

/// Frames that only raise or dispatch an exception (never the code that went wrong).
fn raise_frame(f: &Frame) -> bool {
    let Some(s) = &f.symbol else { return false };
    let s = s.rsplit("::").next().unwrap_or(s);
    matches!(
        s,
        "RaiseException"
            | "RtlRaiseException"
            | "RtlRaiseStatus"
            | "NtRaiseException"
            | "KiUserExceptionDispatcher"
            | "RtlUserExceptionDispatcher"
            | "_CxxThrowException"
            | "CxxThrowException"
            | "__CxxThrowException"
            | "_purecall"
            | "abort"
            | "raise"
            | "_invalid_parameter"
            | "_invalid_parameter_noinfo"
            | "_invalid_parameter_noinfo_noreturn"
            | "__report_gsfailure"
            | "__fastfail"
            | "RtlFailFast"
    )
}

/// The frames a signature keeps: leading raise frames dropped (all kept when every one would
/// go), at most MAX_FRAMES.
fn keep_frames(frames: Vec<Frame>) -> Vec<Frame> {
    let skip = frames.iter().take_while(|f| raise_frame(f)).count();
    let skip = if skip == frames.len() { 0 } else { skip };
    frames.into_iter().skip(skip).take(MAX_FRAMES).collect()
}

/// What a parser found, before the frames are trimmed.
struct Found {
    kind: Kind,
    exception: String,
    detail: Option<String>,
    frames: Vec<Frame>,
    /// The faulting module and RVA when no frame names one (the pc in the Modules table).
    fallback: Option<(String, u64)>,
    program: Option<String>,
    code: Option<String>,
    key_frames: usize,
}

impl Found {
    fn new(kind: Kind, exception: String) -> Found {
        Found {
            kind,
            exception,
            detail: None,
            frames: Vec::new(),
            fallback: None,
            program: None,
            code: None,
            key_frames: KEY_FRAMES,
        }
    }

    fn finish(mut self) -> Signature {
        clip(&mut self.exception);
        if let Some(d) = &mut self.detail {
            clip(d);
        }
        let frames = keep_frames(self.frames);
        let (module, rva) = match frames.first() {
            Some(f) if f.module != "?" => (Some(f.module.clone()), f.rva),
            _ => match self.fallback {
                Some((m, r)) if m != "?" => (Some(m), Some(r)),
                _ => (None, None),
            },
        };
        Signature {
            kind: self.kind,
            exception: self.exception,
            detail: self.detail,
            module,
            rva,
            frames,
            key_frames: self.key_frames,
            program: self.program,
            code: self.code,
        }
    }
}

/// Cut to MAX_SYMBOL bytes (a prefix such as "signal_" or "float_" may push a name past it).
fn clip(s: &mut String) {
    let mut e = s.len().min(MAX_SYMBOL);
    while !s.is_char_boundary(e) {
        e -= 1;
    }
    s.truncate(e);
}

// ---- winedbg ---------------------------------------------------------------------------------

/// A Modules row: base, end, name.
type Module = (u64, u64, String);

/// winedbg's "info share" table: rows "PE  <lo>-<hi>  <debug info>  <name>" (the address columns
/// may be padded after the dash; nested rows start with a backslash and a dash).
fn modules(lines: &[&str]) -> Vec<Module> {
    let Some(start) = lines.iter().position(|l| l.trim() == "Modules:") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for l in &lines[start + 1..] {
        let t = l.trim();
        if t.is_empty() || (t.ends_with(':') && !t.contains(' ')) || out.len() == MAX_MODULES {
            break;
        }
        let t = t.trim_start_matches(['\\', '-']);
        let mut toks: Vec<String> = Vec::new();
        for w in t.split_whitespace() {
            match toks.last_mut() {
                Some(p) if p.ends_with('-') => p.push_str(w),
                _ => toks.push(w.to_string()),
            }
        }
        if toks.len() < 3
            || !(toks[0].contains("PE") || toks[0].contains("ELF") || toks[0].contains("Mach"))
        {
            continue;
        }
        let Some((lo, hi)) = toks[1].split_once('-') else {
            continue;
        };
        let (Some(lo), Some(hi)) = (hex(lo), hex(hi)) else {
            continue;
        };
        if hi <= lo {
            continue;
        }
        let name = toks.last().map(|s| module_name(s)).unwrap_or_default();
        out.push((lo, hi, name));
    }
    out
}

/// The module an address is in (the smallest row holding it) and its RVA there.
fn module_of(mods: &[Module], a: u64) -> Option<(String, u64)> {
    mods.iter()
        .filter(|(lo, hi, _)| *lo <= a && a < *hi)
        .min_by_key(|(lo, hi, _)| hi - lo)
        .map(|(lo, _, n)| (n.clone(), a - lo))
}

/// One Backtrace line: "=>0 0x68123450 in libcef (+0x123450) (0x0019f200)",
/// "  1 0x7b00f123 RaiseException+0x45() in kernelbase (0x0033f2a8)",
/// "  2 0x0040abcd func+0x12(a=1) [x.c:12] in app (0x0012ff00)".
fn backtrace_frame(line: &str, mods: &[Module]) -> Option<Frame> {
    let t = line.trim_start();
    let t = t.strip_prefix("=>").unwrap_or(t);
    let n = t.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 {
        return None;
    }
    let rest = t[n..].trim_start();
    let addr_txt = rest.strip_prefix("0x")?;
    let alen = addr_txt.bytes().take_while(u8::is_ascii_hexdigit).count();
    let addr = hex(&addr_txt[..alen]);
    let rest = addr_txt[alen..].trim_start();
    let (sym_part, module_part) = match rest.rfind(" in ") {
        Some(i) => (&rest[..i], Some(&rest[i + 4..])),
        None => match rest.strip_prefix("in ") {
            Some(m) => ("", Some(m)),
            None => (rest, None),
        },
    };
    let mut rva = None;
    let module = match module_part {
        Some(m) => {
            if let Some(i) = m.find("(+0x") {
                rva = lead_hex(&m[i + 4..]);
            }
            module_name(m.split_whitespace().next().unwrap_or(""))
        }
        None => "?".into(),
    };
    let sym_part = sym_part.trim();
    // a bare "(0x...)" frame pointer is not a symbol
    let symbol = if sym_part.is_empty() || sym_part.starts_with("(0x") {
        None
    } else {
        symbol_name(sym_part)
    };
    let (module, rva) = match (rva, addr) {
        (Some(_), _) => (module, rva),
        (None, Some(a)) => match module_of(mods, a) {
            Some((m, r)) if module == "?" || m == module => (m, Some(r)),
            _ => (module, None),
        },
        _ => (module, None),
    };
    Some(Frame {
        module,
        rva,
        symbol,
    })
}

/// The exception line's parts: (exception, detail, code, pc).
type ExceptionLine = (String, Option<String>, Option<String>, Option<u64>);

/// The "Unhandled exception: <what> in <n>-bit code (0x<pc>)." line.
fn exception_line(lines: &[&str]) -> Option<ExceptionLine> {
    let l = lines
        .iter()
        .find_map(|l| l.trim_start().strip_prefix("Unhandled exception: "))?;
    let l = l.trim_end().trim_end_matches('.');
    let (what, code, pc) = match l.rfind(" code (") {
        Some(i) => {
            let head = &l[..i];
            let pc = lead_hex(&l[i + 7..]);
            let (what, code) = match head.rfind(" in ") {
                Some(j) => {
                    let c = &head[j + 4..];
                    let code = if c.contains("wow64") {
                        Some("wow64".to_string())
                    } else if c.contains("32-bit") {
                        Some("32".into())
                    } else if c.contains("64-bit") {
                        Some("64".into())
                    } else {
                        None
                    };
                    (&head[..j], code)
                }
                None => (head, None),
            };
            (what, code, pc)
        }
        None => (l, None, None),
    };
    let what = what.trim();
    let lower = what.to_ascii_lowercase();
    let (exc, detail) = if let Some(rest) = lower.strip_prefix("page fault on ") {
        let access = match rest.split_whitespace().next().unwrap_or("") {
            a @ ("read" | "write" | "execute") => a,
            _ => "unknown",
        };
        let addr = rest.split_once(" to ").and_then(|(_, a)| lead_hex(a));
        let class = match addr {
            Some(a) if a < NULL_PAGE => "null",
            Some(a) if Some(a) == pc => "pc",
            Some(_) => "other",
            None => "unknown",
        };
        (
            "access_violation".to_string(),
            Some(format!("{access}:{class}")),
        )
    } else if let Some(rest) = what.strip_prefix("unimplemented function ") {
        let f = rest.strip_suffix(" called").unwrap_or(rest);
        // "C:\\x\\foo.dll.Bar": the module's file name and the function, never a path
        (
            "stub".to_string(),
            symbol_name(f.rsplit(['/', '\\']).next().unwrap_or(f)),
        )
    } else if lower.starts_with("0x") {
        match lead_hex(&lower) {
            Some(c) => match code_name(c) {
                Some(n) => (n.to_string(), None),
                None => (format!("{c:#010x}"), None),
            },
            None => ("unknown".into(), None),
        }
    } else if lower.starts_with("c++ exception") {
        ("cxx".to_string(), None)
    } else {
        let n = match lower.as_str() {
            "illegal instruction" => "illegal_instruction".to_string(),
            "privileged instruction" => "privileged_instruction".into(),
            "stack overflow" => "stack_overflow".into(),
            "divide by zero" => "int_divide_by_zero".into(),
            "overflow" => "int_overflow".into(),
            "array bounds" => "array_bounds".into(),
            "breakpoint" => "breakpoint".into(),
            "single step" => "single_step".into(),
            "alignment" => "misalignment".into(),
            "assertion failed" => "assertion".into(),
            "wait failed on critical section" => "deadlock".into(),
            "stack buffer overrun" => "stack_buffer_overrun".into(),
            "invalid parameter" => "invalid_parameter".into(),
            "invalid parameter in c runtime" => "invalid_crt_parameter".into(),
            w if w.contains("float") => {
                let w = word(w);
                if w.starts_with("float") {
                    w
                } else {
                    format!("float_{w}")
                }
            }
            w => {
                let w = word(w);
                if w.is_empty() { "unknown".into() } else { w }
            }
        };
        (n, None)
    };
    Some((exc, detail, code, pc))
}

fn report_program(lines: &[&str]) -> Option<String> {
    lines.iter().take(6).find_map(|l| {
        let rest = l.trim().strip_prefix("Process: ")?;
        let path = rest.split_once(' ').map_or(rest, |(_, p)| p);
        program_name(path)
    })
}

fn windows(lines: &[&str]) -> Option<Signature> {
    let (exception, detail, code, pc) = exception_line(lines)?;
    let mods = modules(lines);
    let mut f = Found::new(Kind::Windows, exception);
    if let Some(bt) = lines.iter().position(|l| l.trim() == "Backtrace:") {
        for l in &lines[bt + 1..] {
            if f.frames.len() == MAX_PARSED_FRAMES {
                break;
            }
            match backtrace_frame(l, &mods) {
                Some(fr) => f.frames.push(fr),
                None if l.trim().is_empty() => continue,
                None => break,
            }
        }
    }
    if lines
        .iter()
        .any(|l| l.trim_start().starts_with("x64 view ("))
    {
        f.key_frames = 1;
    }
    f.detail = detail;
    f.code = code;
    f.fallback = pc.and_then(|a| module_of(&mods, a));
    f.program = report_program(lines);
    Some(f.finish())
}

// ---- the host handler's report ------------------------------------------------------------------

fn host(lines: &[&str]) -> Option<Signature> {
    let l = lines
        .iter()
        .find_map(|l| l.trim().strip_prefix("Host exception: "))?;
    let exception = l
        .split(", ")
        .find_map(|p| {
            let rest = p.trim().strip_prefix("signal ")?;
            let mut it = rest.split_whitespace();
            let n = it.next().unwrap_or("");
            Some(match it.next() {
                Some(name) if name.starts_with("SIG") => word(name).to_ascii_uppercase(),
                _ => format!("signal_{}", word(n)),
            })
        })
        .unwrap_or_else(|| {
            word(l.split_whitespace().next().unwrap_or("host")).to_ascii_uppercase()
        });
    let mut f = Found::new(Kind::Host, exception);
    if let Some(start) = lines.iter().position(|l| l.trim() == "Crashed thread:") {
        for l in &lines[start + 1..] {
            let t = l.trim();
            if t.is_empty() || f.frames.len() == MAX_PARSED_FRAMES {
                break;
            }
            // "0 0x0000000100001234 wine + 0x1234" / "1 0x... libsystem_c.dylib + 0x10 (lr)"; the
            // register line "pc 0x... lr ..." is not a frame
            let mut it = t.splitn(3, ' ');
            let (Some(n), Some(a), Some(rest)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            if !n.bytes().all(|c| c.is_ascii_digit()) || !a.starts_with("0x") {
                continue;
            }
            let rest = rest.trim().trim_end_matches("(lr)").trim();
            f.frames.push(match rest.rsplit_once(" + ") {
                Some((m, off)) => Frame {
                    module: module_name(m),
                    rva: lead_hex(off),
                    symbol: None,
                },
                None => Frame {
                    module: "?".into(),
                    rva: None,
                    symbol: None,
                },
            });
        }
    }
    f.program = report_program(lines);
    Some(f.finish())
}

// ---- .NET ----------------------------------------------------------------------------------------

fn dotnet_type(s: &str) -> Option<String> {
    let t = s.trim().split([':', ' ']).next().unwrap_or("");
    let ok = t.contains('.')
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '\u{60}' | '+'));
    ok.then(|| t.chars().take(MAX_SYMBOL).collect())
}

fn dotnet(lines: &[&str]) -> Option<Signature> {
    let (i, head) = lines.iter().enumerate().find_map(|(i, l)| {
        let t = l.trim_start();
        let rest = t
            .strip_prefix("Unhandled exception. ")
            .or_else(|| t.strip_prefix("Unhandled Exception: "))?;
        Some((i, rest))
    })?;
    let mut f = Found::new(Kind::Dotnet, dotnet_type(head)?);
    // the innermost "---> T:" of the header line and the lines before the first frame
    let mut inner = None;
    let mut scan = |s: &str| {
        let mut rest = s;
        while let Some(k) = rest.find("---> ") {
            rest = &rest[k + 5..];
            if let Some(t) = dotnet_type(rest) {
                inner = Some(t);
            }
        }
    };
    scan(head);
    for l in lines[i + 1..].iter().take(4096) {
        let t = l.trim_start();
        if let Some(fr) = t.strip_prefix("at ") {
            if f.frames.len() < MAX_PARSED_FRAMES {
                let fr = fr.split(" in ").next().unwrap_or(fr);
                if let Some(s) = symbol_name(fr) {
                    f.frames.push(Frame {
                        module: "clr".into(),
                        rva: None,
                        symbol: Some(s),
                    });
                }
            }
        } else if t.starts_with("--- End of inner exception stack trace ---") {
            // the outer exception's frames follow; the first (innermost) block is the one kept
            break;
        } else if f.frames.is_empty() {
            scan(t);
        } else {
            break;
        }
    }
    f.detail = inner;
    Some(f.finish())
}

// ---- Java hs_err ---------------------------------------------------------------------------------

fn java(lines: &[&str]) -> Option<Signature> {
    let mut exception = None;
    let mut detail = None;
    let mut frames = Vec::new();
    for (i, l) in lines.iter().enumerate().take(256) {
        let Some(t) = l.strip_prefix('#') else {
            continue;
        };
        let t = t.trim();
        if exception.is_none() {
            if t.starts_with("EXCEPTION_") || t.starts_with("SIG") {
                let name = t.split_whitespace().next().unwrap_or("");
                exception = Some(match name.strip_prefix("EXCEPTION_") {
                    Some(n) => word(n),
                    None => word(name).to_ascii_uppercase(),
                });
            } else if let Some(rest) = t.strip_prefix("Internal Error (") {
                exception = Some("internal_error".into());
                detail = source_file(rest.split(')').next().unwrap_or(""));
            } else if t.starts_with("There is insufficient memory")
                || t.starts_with("Out of Memory Error")
            {
                exception = Some("out_of_memory".into());
            }
        }
        if t == "Problematic frame:"
            && let Some(n) = lines.get(i + 1).and_then(|n| n.strip_prefix('#'))
        {
            frames.extend(java_frame(n.trim()));
        }
    }
    let mut f = Found::new(Kind::Java, exception?);
    f.detail = detail;
    f.frames = frames;
    Some(f.finish())
}

/// The file name of "d:/a/jdk/src/g1HeapRegion.cpp:123" (no directories, so no user name, and
/// no line number).
fn source_file(s: &str) -> Option<String> {
    let s = match s.rsplit_once(':') {
        Some((p, n)) if n.trim().bytes().all(|b| b.is_ascii_digit()) => p,
        _ => s,
    };
    symbol_name(s.rsplit(['/', '\\']).next().unwrap_or(s))
}

/// "V  [jvm.dll+0x3a1b2c]  G1Foo::bar()+0x1c" / "C  [ntdll.dll+0x1234]" / "j  java.lang.Foo.bar()V+5".
fn java_frame(t: &str) -> Option<Frame> {
    let mut it = t.splitn(2, char::is_whitespace);
    let ty = it.next()?;
    let rest = it.next().unwrap_or("").trim();
    if let Some(b) = rest.strip_prefix('[') {
        let (inside, after) = b.split_once(']').unwrap_or((b, ""));
        let (m, off) = match inside.split_once("+0x") {
            Some((m, o)) => (m, lead_hex(o)),
            None => (inside, None),
        };
        let symbol = after.split_whitespace().next().and_then(symbol_name);
        return Some(Frame {
            module: module_name(m),
            rva: if symbol.is_some() { None } else { off },
            symbol,
        });
    }
    if matches!(ty, "j" | "J" | "A") {
        let m = rest.split_whitespace().next().unwrap_or("");
        return Some(Frame {
            module: "java".into(),
            rva: None,
            symbol: symbol_name(m.split('(').next().unwrap_or(m)),
        });
    }
    None
}

// ---- madExcept (Delphi) --------------------------------------------------------------------------

fn madexcept(lines: &[&str]) -> Option<Signature> {
    let i = lines.iter().take(400).position(|l| {
        let t = l.trim_start();
        t.starts_with("exception class") && t.contains(':')
    })?;
    let class = lines[i].split_once(':')?.1.trim();
    let mut f = Found::new(
        Kind::Delphi,
        symbol_name(class.split_whitespace().next().unwrap_or(""))?,
    );
    // the first thread block after the header: "main thread ($1a2c):" then
    // "0040a1b2 +0e TreeSize.exe System  12  +0 @FreeMem"
    if let Some(t) = lines[i..].iter().take(400).position(|l| {
        let t = l.trim();
        t.contains("thread") && t.ends_with("):")
    }) {
        for l in &lines[i + t + 1..] {
            let toks: Vec<&str> = l.split_whitespace().collect();
            if toks.len() < 3
                || hex(toks[0]).is_none()
                || !toks[1].starts_with('+')
                || f.frames.len() == MAX_PARSED_FRAMES
            {
                break;
            }
            let func = toks.last().filter(|x| {
                toks.len() >= 5 && !x.starts_with('+') && !x.bytes().all(|c| c.is_ascii_digit())
            });
            let symbol = match (toks.get(3), func) {
                (Some(unit), Some(x)) => symbol_name(&format!("{unit}.{x}")),
                _ => None,
            };
            // madExcept prints absolute addresses: without a unit and function they are not stable
            f.frames.push(Frame {
                module: module_name(toks[2]),
                rva: None,
                symbol,
            });
        }
    }
    Some(f.finish())
}

#[cfg(test)]
mod tests;
