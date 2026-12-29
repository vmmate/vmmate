//! `vmmate diagnostics [--json] preview|save` (release checklist R6, the status-bar app's
//! "Collect Diagnostics…"): what a person can hand to support when something went wrong, made
//! on this Mac and never sent anywhere.
//!
//! Collected, newest first, each file capped at [`FILE_CAP`] and all of it at [`TOTAL_CAP`]:
//! versions (vmmate, the app bundle, the engine and its manifest, macOS, the chip, free disk of
//! the data folder); the environment list (ids, base, engine, app names, sizes; none of their
//! files); the Windows crash reports the engine writes to `C:\ProgramData\vmmate\crashes` of each
//! environment (crash.rs); macOS crash reports of vmmate's own processes (maccrash.rs's rules:
//! `~/Library/Logs/DiagnosticReports`, not privacy-protected); the resident controller's log, the
//! host crash handler's reports (`logs/host-crashes`), and the newest run records (`run.json`).
//!
//! Never collected: anything else of an environment's `drive_c`, registry hives, shared folders
//! and grant targets, the person's files, Keychain, Steam data, environment variables. Every text
//! is redacted ([`Redactor`]): the home folder, the data folder, the user name, the full name and
//! the computer's names become placeholders. No link is followed: files are opened `O_NOFOLLOW`
//! below their root with every directory on the way opened the same way (guestfs.rs), and only
//! regular files are read.
//!
//! `save` writes `<data>/diagnostics/vmmate-diagnostics-<UTC time>/` (0700, files 0600) and a zip
//! of it made by `/usr/bin/ditto -c -k --keepParent`; the newest [`KEEP_SAVED`] are kept.

use std::ffi::CString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// Most bytes of one collected file (logs keep their end, reports their start).
pub const FILE_CAP: u64 = 256 * 1024;
/// Most bytes of all collected files together.
pub const TOTAL_CAP: u64 = 8 * 1024 * 1024;
/// Windows crash reports collected (newest of all environments).
const MAX_WIN_CRASHES: usize = 20;
/// macOS crash reports collected (newest, of the last [`MAC_CRASH_DAYS`] days).
const MAX_MAC_CRASHES: usize = 10;
const MAC_CRASH_DAYS: u64 = 30;
/// Bytes of a macOS report read to parse it (maccrash.rs reads as much).
const MAC_PARSE_CAP: u64 = 8 * 1024 * 1024;
/// Host crash handler reports collected.
const MAX_HOST_CRASHES: usize = 10;
/// Run records collected.
const MAX_RUNS: usize = 5;
/// Most names read of one directory.
const MAX_NAMES: usize = 20_000;
/// Most environments listed.
const MAX_ENVS: usize = 500;
/// Most apps explained in `app-profiles.json`.
const MAX_PROFILE_APPS: usize = 32;
/// Most entries visited to size one environment.
const SIZE_WALK_MAX: usize = 200_000;
/// Saved diagnostics kept in `<data>/diagnostics` (older ones are removed by `save`).
const KEEP_SAVED: usize = 5;
/// The folder below the data folder `save` writes to.
pub const DIR: &str = "diagnostics";
/// The saved folders' name prefix.
const PREFIX: &str = "vmmate-diagnostics-";

/// What is never collected (shown with every preview).
pub const NEVER: &str = "Never included: your files, anything inside the Windows drives other than crash reports, registry hives, shared folders, Keychain, Steam data, environment variables. Your home folder, user name and computer name are replaced by placeholders.";

/// One collected file: its name in the saved folder, a one-line description, the redacted text.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub name: String,
    pub description: String,
    pub text: String,
    /// Cut at [`FILE_CAP`].
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Collected {
    pub items: Vec<Item>,
    /// Items left out because the total reached [`TOTAL_CAP`].
    pub skipped: Vec<String>,
}

impl Collected {
    pub fn total(&self) -> u64 {
        self.items.iter().map(|i| i.text.len() as u64).sum()
    }

    /// Add an item while the total stays within the cap (else it is named in `skipped`).
    fn push(&mut self, it: Item) {
        if self.total() + it.text.len() as u64 > TOTAL_CAP {
            self.skipped.push(it.name);
            return;
        }
        // names are unique in the folder
        let mut name = it.name.clone();
        let mut n = 2;
        while self.items.iter().any(|i| i.name == name) {
            name = match it.name.rsplit_once('.') {
                Some((stem, ext)) => format!("{stem}-{n}.{ext}"),
                None => format!("{}-{n}", it.name),
            };
            n += 1;
        }
        self.items.push(Item { name, ..it });
    }
}

// ---- Redaction ----

/// Replaces the person's identifying strings in collected text: paths (the data folder, the home
/// folder) anywhere, names (user, full name, computer names) where they stand as a word. ASCII
/// case is ignored.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    /// (needle, placeholder, whole word only), longest needle first.
    subs: Vec<(String, &'static str, bool)>,
}

impl Redactor {
    pub fn new(paths: &[(String, &'static str)], words: &[(String, &'static str)]) -> Redactor {
        let mut subs: Vec<(String, &'static str, bool)> = Vec::new();
        for (p, r) in paths {
            let p = p.trim_end_matches('/');
            if p.len() > 1 {
                subs.push((p.to_string(), r, false));
            }
        }
        for (w, r) in words {
            let w = w.trim();
            if !w.is_empty() {
                subs.push((w.to_string(), r, true));
            }
        }
        // longest first: the data folder before the home folder holding it
        subs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.2.cmp(&b.2)));
        subs.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
        Redactor { subs }
    }

    /// This Mac's: `home` (the data folder), the account's home folder, user name and full name
    /// (from the user database and `HOME`/`USER`), and the computer, local host and host names.
    pub fn from_host(home: &Path) -> Redactor {
        let mut paths = vec![(home.to_string_lossy().into_owned(), "<data>")];
        if let Ok(c) = std::fs::canonicalize(home) {
            paths.push((c.to_string_lossy().into_owned(), "<data>"));
        }
        let mut words = Vec::new();
        let pw = passwd();
        if let Some((name, dir, gecos)) = &pw {
            paths.push((dir.clone(), "<home>"));
            words.push((name.clone(), "<user>"));
            if gecos.chars().filter(|c| c.is_alphanumeric()).count() >= 2 {
                words.push((gecos.clone(), "<name>"));
            }
        }
        if let Some(h) = std::env::var_os("HOME") {
            paths.push((h.to_string_lossy().into_owned(), "<home>"));
        }
        for k in ["USER", "LOGNAME"] {
            if let Ok(u) = std::env::var(k) {
                words.push((u, "<user>"));
            }
        }
        for what in ["ComputerName", "LocalHostName"] {
            if let Some(n) = host_tool("/usr/sbin/scutil", &["--get", what]) {
                words.push((n, "<computer>"));
            }
        }
        if let Some(h) = hostname() {
            if let Some(short) = h.strip_suffix(".local") {
                words.push((short.to_string(), "<computer>"));
            }
            words.push((h, "<computer>"));
        }
        Redactor::new(&paths, &words)
    }

    pub fn apply(&self, text: &str) -> String {
        let mut s = text.to_string();
        for (needle, rep, word) in &self.subs {
            s = replace_ci(&s, needle, rep, *word);
        }
        let s = redact_secrets(&redact_users(&s));
        redact_ipv4(&redact_ipv6_and_mac(&redact_emails(&s)))
    }
}

/// Any `/Users/<name>` (another account's home too; any case, the volume is case-insensitive)
/// as `/Users/<user>`; `/Users/Shared` stays.
fn redact_users(text: &str) -> String {
    // ASCII lowercase keeps every byte offset
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(i) = lower[at..].find("/users/").map(|i| i + at) {
        let start = i + "/users/".len();
        out.push_str(&text[at..start]);
        let tail = &text[start..];
        let end = tail
            .find(|c: char| c == '/' || c == '"' || c == '\'' || c.is_whitespace() || c == ':')
            .unwrap_or(tail.len());
        let name = &tail[..end];
        if name.is_empty() || name.eq_ignore_ascii_case("Shared") || name.starts_with('<') {
            out.push_str(name);
        } else {
            out.push_str("<user>");
        }
        at = start + end;
    }
    out.push_str(&text[at..]);
    out
}

/// Free-text secrets: `Bearer <token>`, `token=…`/`password: …` (and secret, passwd, apikey,
/// api_key, auth), and the word after a `-password`/`--password` flag.
fn redact_secrets(text: &str) -> String {
    const KEYS: &[&str] = &[
        "password", "passwd", "token", "secret", "apikey", "api_key", "auth",
    ];
    let lower = text.to_ascii_lowercase();
    let lower = lower.as_bytes();
    let b = text.as_bytes();
    let stop = |c: u8| c.is_ascii_whitespace() || b"&\"',;)]}".contains(&c);
    let mut cuts: Vec<(usize, usize)> = vec![];
    let value_from = |mut j: usize| {
        while j < b.len() && b[j] == b' ' {
            j += 1;
        }
        let st = j;
        while j < b.len() && !stop(b[j]) {
            j += 1;
        }
        (st, j)
    };
    let mut i = 0;
    while i < b.len() {
        if lower[i..].starts_with(b"bearer ") {
            let (st, en) = value_from(i + 7);
            if en > st {
                cuts.push((st, en));
            }
            i = en.max(i + 1);
            continue;
        }
        let at_word = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        // `Authorization: Basic <credentials>` (or any scheme): the credentials
        if at_word && lower[i..].starts_with(b"authorization") {
            let mut j = i + "authorization".len();
            while j < b.len() && b[j] == b' ' {
                j += 1;
            }
            if j < b.len() && (b[j] == b':' || b[j] == b'=') {
                let (s1, e1) = value_from(j + 1);
                // a scheme word (Basic, Digest, Bearer, ...) then the credentials
                let (st, en) = if e1 < b.len() && b[e1] == b' ' && e1 > s1 {
                    let (s2, e2) = value_from(e1);
                    if e2 > s2 { (s2, e2) } else { (s1, e1) }
                } else {
                    (s1, e1)
                };
                if en > st {
                    cuts.push((st, en));
                }
                i = en.max(i + 1);
                continue;
            }
        }
        if let Some(k) = KEYS
            .iter()
            .find(|k| at_word && lower[i..].starts_with(k.as_bytes()))
        {
            let mut j = i + k.len();
            // `key = value`: spaces before the separator too
            let mut sep = j;
            while sep < b.len() && b[sep] == b' ' {
                sep += 1;
            }
            if sep < b.len() && (b[sep] == b'=' || b[sep] == b':') {
                j = sep;
            }
            if j < b.len() && (b[j] == b'=' || b[j] == b':') {
                j += 1;
                // a JSON value is the JSON redaction's business
                if !(j < b.len() && b[j] == b'"')
                    && !(j + 1 < b.len() && b[j] == b' ' && b[j + 1] == b'"')
                {
                    let (st, en) = value_from(j);
                    if en > st {
                        cuts.push((st, en));
                    }
                    i = en.max(i + 1);
                    continue;
                }
            } else if *k == "password" && i >= 1 && b[i - 1] == b'-' && j < b.len() && b[j] == b' '
            {
                let (st, en) = value_from(j);
                if en > st {
                    cuts.push((st, en));
                }
                i = en.max(i + 1);
                continue;
            }
        }
        i += 1;
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (st, en) in cuts {
        if st < last || !text.is_char_boundary(st) || !text.is_char_boundary(en) {
            continue;
        }
        out.push_str(&text[last..st]);
        out.push_str("<left out>");
        last = en;
    }
    out.push_str(&text[last..]);
    out
}

/// MAC addresses (`aa:bb:cc:dd:ee:ff`) as `<mac>`, IPv6 addresses (eight groups, or `::`
/// shortened; not `::1`) as `<ip>`. Clock times (`12:34:56`) are neither.
fn redact_ipv6_and_mac(text: &str) -> String {
    let b = text.as_bytes();
    let tok = |c: u8| c.is_ascii_hexdigit() || c == b':';
    let mut out = String::with_capacity(text.len());
    let (mut last, mut i) = (0, 0);
    while i < b.len() {
        if tok(b[i]) && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b':')) {
            let mut j = i;
            while j < b.len() && tok(b[j]) {
                j += 1;
            }
            if j < b.len() && (b[j].is_ascii_alphanumeric()) {
                i = j;
                continue;
            }
            // `::ffff:192.168.1.10` (an IPv4-mapped IPv6 address): the dotted tail with it
            if j < b.len() && b[j] == b'.' && text[i..j].contains("::") {
                let mut k = j;
                while k < b.len() && (b[k].is_ascii_digit() || b[k] == b'.') {
                    k += 1;
                }
                let v4 = &text[text[..j].rfind(':').map_or(i, |c| c + 1)..k];
                let quad = v4.split('.').count() == 4
                    && v4.split('.').all(|o| {
                        !o.is_empty() && o.len() <= 3 && o.parse::<u16>().is_ok_and(|n| n < 256)
                    });
                if quad && !(k < b.len() && b[k].is_ascii_alphanumeric()) {
                    out.push_str(&text[last..i]);
                    out.push_str("<ip>");
                    last = k;
                    i = k;
                    continue;
                }
            }
            let t = &text[i..j];
            let groups: Vec<&str> = t.split(':').collect();
            let colons = groups.len() - 1;
            // `0:1c:42:a:b:c` too (arp and ifconfig print short octets)
            let mac = colons == 5 && groups.iter().all(|g| !g.is_empty() && g.len() <= 2);
            let v6 = groups.iter().all(|g| g.len() <= 4)
                && (colons == 7 && groups.iter().all(|g| !g.is_empty())
                    || (t.contains("::")
                        && colons >= 2
                        && groups.iter().filter(|g| !g.is_empty()).count() >= 2));
            if mac || v6 {
                out.push_str(&text[last..i]);
                out.push_str(if mac { "<mac>" } else { "<ip>" });
                last = j;
            }
            i = j;
            continue;
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

/// A Mac crash report's machine and boot identifiers (`crashReporterKey`, `sleepWakeUUID`,
/// `bootSessionUUID`) left out of its text.
fn drop_ips_ids(text: &str) -> String {
    let mut s = text.to_string();
    for k in ["crashReporterKey", "sleepWakeUUID", "bootSessionUUID"] {
        let pat = format!("\"{k}\"");
        let mut from = 0;
        while let Some(p) = s[from..].find(&pat).map(|p| p + from) {
            let after = p + pat.len();
            let Some(q1) = s[after..].find('"').map(|q| q + after + 1) else {
                break;
            };
            // only `"key" : "value"`
            if !s[after..q1 - 1].trim().eq(":") {
                from = after;
                continue;
            }
            let Some(q2) = s[q1..].find('"').map(|q| q + q1) else {
                break;
            };
            s.replace_range(q1..q2, "<left out>");
            from = q1;
        }
    }
    s
}

/// Email addresses (`a.b+c@host.tld`) replaced by `<email>`.
fn redact_emails(text: &str) -> String {
    let b = text.as_bytes();
    let local = |c: u8| c.is_ascii_alphanumeric() || b"._%+-".contains(&c);
    let domain = |c: u8| c.is_ascii_alphanumeric() || c == b'.' || c == b'-';
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'@' {
            let mut l = i;
            while l > last && local(b[l - 1]) {
                l -= 1;
            }
            let mut r = i + 1;
            while r < b.len() && domain(b[r]) {
                r += 1;
            }
            while r > i + 1 && b[r - 1] == b'.' {
                r -= 1;
            }
            let dom = &text[i + 1..r];
            if l < i && dom.contains('.') && !dom.starts_with('.') {
                out.push_str(&text[last..l]);
                out.push_str("<email>");
                last = r;
                i = r;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

/// IPv4 addresses replaced by `<ip>`, except loopback (127.x) and 0.0.0.0.
fn redact_ipv4(text: &str) -> String {
    let b = text.as_bytes();
    let edge = |c: u8| c.is_ascii_alphanumeric() || c == b'.';
    let mut out = String::with_capacity(text.len());
    let (mut last, mut i) = (0, 0);
    while i < b.len() {
        if b[i].is_ascii_digit() && (i == 0 || !edge(b[i - 1])) {
            let mut j = i;
            let mut parts = 0;
            let mut ok = true;
            loop {
                let st = j;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                let n = &text[st..j];
                if n.is_empty() || n.len() > 3 || n.parse::<u16>().map_or(true, |v| v > 255) {
                    ok = false;
                    break;
                }
                parts += 1;
                if parts == 4 || j >= b.len() || b[j] != b'.' {
                    break;
                }
                j += 1;
            }
            if ok && parts == 4 && b.get(j).is_none_or(|c| !edge(*c)) {
                let ip = &text[i..j];
                if !(ip.starts_with("127.") || ip == "0.0.0.0") {
                    out.push_str(&text[last..i]);
                    out.push_str("<ip>");
                    last = j;
                }
                i = j;
                continue;
            }
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

/// `text` with every ASCII-case-insensitive occurrence of `needle` replaced (with `word`, only
/// where no letter or digit touches it on either side).
fn replace_ci(text: &str, needle: &str, rep: &str, word: bool) -> String {
    if needle.is_empty() || needle.len() > text.len() {
        return text.to_string();
    }
    let hay = text.as_bytes();
    let pat = needle.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b >= 0x80;
    let mut out = String::with_capacity(text.len());
    let (mut i, mut last) = (0, 0);
    while i + pat.len() <= hay.len() {
        let hit = hay[i..i + pat.len()].eq_ignore_ascii_case(pat)
            && text.is_char_boundary(i)
            && text.is_char_boundary(i + pat.len())
            && (!word
                || ((i == 0 || !is_word(hay[i - 1]))
                    && hay.get(i + pat.len()).is_none_or(|b| !is_word(*b))));
        if hit {
            out.push_str(&text[last..i]);
            out.push_str(rep);
            i += pat.len();
            last = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&text[last..]);
    out
}

/// (user name, home folder, full name) of this process's user, from the user database.
fn passwd() -> Option<(String, String, String)> {
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: a zeroed passwd is a valid out buffer.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: getuid has no preconditions; pw, buf and res are valid out pointers sized as passed.
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut pw,
            buf.as_mut_ptr(),
            buf.len(),
            &mut res,
        )
    };
    if rc != 0 || res.is_null() {
        return None;
    }
    let s = |p: *const libc::c_char| {
        if p.is_null() {
            String::new()
        } else {
            // SAFETY: getpwuid_r's strings are NUL-terminated inside `buf`, alive here.
            unsafe { std::ffi::CStr::from_ptr(p) }
                .to_string_lossy()
                .into_owned()
        }
    };
    let gecos = s(pw.pw_gecos);
    let full = gecos.split(',').next().unwrap_or("").trim().to_string();
    Some((s(pw.pw_name), s(pw.pw_dir), full))
}

fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: buf is a valid writable buffer of the length passed.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    let h = String::from_utf8_lossy(&buf[..end]).trim().to_string();
    (!h.is_empty()).then_some(h)
}

/// One of Apple's tools at a fixed absolute path, with no environment, stdin from /dev/null:
/// its trimmed output when it succeeded.
#[allow(
    clippy::disallowed_methods,
    reason = "Apple's own tools on the host (scutil, sw_vers, sysctl, plutil, ditto) at fixed paths, never an engine process; no guest input in the arguments"
)]
fn host_tool(prog: &'static str, args: &[&str]) -> Option<String> {
    let o = crate::policy::clean_signal_mask(&mut std::process::Command::new(prog))
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let t = String::from_utf8_lossy(&o.stdout).trim().to_string();
    (o.status.success() && !t.is_empty()).then_some(t)
}

// ---- Reading files without following links ----

/// The regular files in `dir` (below `root`, no link followed on the way or of the entries), as
/// (mtime ms, name), newest first.
fn files_in(root: &Path, dir: &Path) -> Vec<(u64, String)> {
    let Ok(fd) = crate::guestfs::open_dir(root, dir) else {
        return Vec::new();
    };
    let Ok(names) = crate::guestfs::list_at_max(&fd, dir, MAX_NAMES) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for n in names {
        // SAFETY: a zeroed stat is a valid out buffer.
        // SAFETY: libc::stat is plain data; all-zero is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fd is open, n NUL-terminated, st a local out buffer; no link followed.
        let ok = unsafe {
            libc::fstatat(
                fd.as_raw_fd(),
                n.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0;
        if !ok || st.st_mode & libc::S_IFMT != libc::S_IFREG {
            continue;
        }
        let ms = (st.st_mtime.max(0) as u64) * 1000 + (st.st_mtime_nsec.max(0) as u64) / 1_000_000;
        if let Ok(s) = n.into_string() {
            out.push((ms, s));
        }
    }
    out.sort_by(|a, b| b.cmp(a));
    out
}

/// Up to `cap` bytes of the regular file `path` (below `root`, no link followed): its start, or
/// with `tail` its end. (text, cut).
fn read_part(root: &Path, path: &Path, cap: u64, tail: bool) -> Option<(String, bool)> {
    let mut f = crate::guestfs::open_file(root, path).ok()?;
    let len = f.metadata().ok()?.len();
    let cut = len > cap;
    if cut && tail {
        f.seek(SeekFrom::Start(len - cap)).ok()?;
    }
    let mut buf = Vec::new();
    f.take(cap).read_to_end(&mut buf).ok()?;
    let mut s = String::from_utf8_lossy(&buf).into_owned();
    if cut && tail {
        // start at a whole line
        if let Some(i) = s.find('\n') {
            s.drain(..=i);
        }
        s.insert_str(0, "[… the start is left out]\n");
    } else if cut {
        s.push_str("\n[… cut]\n");
    }
    Some((s, cut))
}

/// A file name of the saved folder: letters, digits, `.`, `-`, `_` (others become `_`), at most
/// 120 characters, never starting with a dot.
pub fn safe_name(s: &str) -> String {
    let mut n: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    while n.starts_with('.') {
        n.remove(0);
    }
    if n.is_empty() { "_".into() } else { n }
}

/// An id as the controller makes them (environments, runs): letters, digits, `-`, `_`.
fn plain_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Bytes below `p` (no link followed), and whether the walk stopped at [`SIZE_WALK_MAX`].
fn tree_size(p: &Path) -> (u64, bool) {
    let Ok(md) = std::fs::symlink_metadata(p) else {
        return (0, false);
    };
    if !md.is_dir() {
        return (md.len(), false);
    }
    let Ok(fd) = crate::guestfs::open_dir(p, p) else {
        return (0, false);
    };
    let (mut total, mut seen) = (0u64, 0usize);
    let more = size_at(&fd, p, &mut total, &mut seen);
    (total, more)
}

/// [`tree_size`] of an open directory: each level opened from its parent's descriptor
/// (O_NOFOLLOW), each entry stat'ed without following a link, so a running program swapping a
/// folder for a link is never followed. True when the walk stopped at [`SIZE_WALK_MAX`].
fn size_at(fd: &std::os::fd::OwnedFd, shown: &Path, total: &mut u64, seen: &mut usize) -> bool {
    use std::os::fd::AsRawFd as _;
    let Ok(names) = crate::guestfs::list_at_max(fd, shown, SIZE_WALK_MAX + 1 - *seen) else {
        return false;
    };
    for n in names {
        *seen += 1;
        if *seen > SIZE_WALK_MAX {
            return true;
        }
        // SAFETY: libc::stat is plain data; all-zero is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fd is open, n is NUL-terminated, st is a valid out-pointer.
        if unsafe {
            libc::fstatat(
                fd.as_raw_fd(),
                n.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            continue;
        }
        match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => *total += st.st_size as u64,
            libc::S_IFDIR => {
                let os = std::ffi::OsStr::from_bytes(n.as_bytes());
                if let Ok(Some(sub)) = crate::guestfs::open_sub(fd, os, shown)
                    && size_at(&sub, &shown.join(os), total, seen)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Keys whose values are left out of collected JSON (whatever their level).
fn secret_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    ["env", "environment", "vars"].contains(&k.as_str())
        || [
            "token",
            "password",
            "secret",
            "cookie",
            "credential",
            "serial",
            "account",
            "email",
            "args",
            "argv",
            "cmdline",
            "command_line",
        ]
        .iter()
        .any(|w| k.contains(w))
}

fn drop_secrets(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                if secret_key(k) {
                    *x = Value::String("<left out>".into());
                } else {
                    drop_secrets(x);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(drop_secrets),
        _ => {}
    }
}

// ---- Collecting ----

/// Where `collect` looks (tests point it at their own folders).
#[derive(Debug, Clone)]
pub struct Sources {
    /// The data folder (canonical).
    pub home: PathBuf,
    /// The prefix of each environment by id (`Engine::env_dir`).
    pub env_dir: fn(&Path, &str) -> PathBuf,
    /// ReportCrash's folders (maccrash::report_dirs).
    pub mac_dirs: Vec<PathBuf>,
    /// The versions text (host tools; tests give their own).
    pub versions: Option<String>,
    /// `profile_explain` of one program (data folder, environment folder, environment, exe).
    pub profile: fn(&Path, &Path, &str, &str) -> Value,
    /// `crash-signatures.json`: the collected Windows reports' signatures (crash.rs, lane
    /// crash-triage; `VMMATE_CRASH_SIG=1`).
    pub crash_sig: bool,
}

fn default_env_dir(home: &Path, id: &str) -> PathBuf {
    let engine = crate::engine_from_env(home);
    // an environment on a data root (dataroots.rs): its root's prefix while the switch is on and
    // the root is mounted; else the engine's own place, which has nothing (never the root's path)
    let root = std::fs::read(home.join("envs").join(format!("{id}.json")))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["data_root"].as_str().map(str::to_string));
    root.and_then(|r| engine.data_root_env_dir(id, &r).ok())
        .unwrap_or_else(|| engine.env_dir(id))
}

fn default_profile(home: &Path, env_dir: &Path, env: &str, exe: &str) -> Value {
    let engine = crate::engine_from_env(home);
    crate::profile::explain_for_diag(home, engine.install_root(), env_dir, env, exe)
}

impl Sources {
    pub fn host(home: &Path) -> Sources {
        let home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        Sources {
            home,
            env_dir: default_env_dir,
            mac_dirs: crate::maccrash::report_dirs(),
            versions: None,
            profile: default_profile,
            crash_sig: crate::crash::sig_on(),
        }
    }
}

fn versions_text(home: &Path) -> String {
    let mut t = String::new();
    let mut line = |k: &str, v: Option<String>| {
        t.push_str(&format!("{k}: {}\n", v.unwrap_or_else(|| "unknown".into())));
    };
    line(
        "VMMate controller",
        Some(env!("CARGO_PKG_VERSION").to_string()),
    );
    let exe = std::env::current_exe()
        .ok()
        .and_then(|e| std::fs::canonicalize(e).ok());
    let plist = exe.as_deref().and_then(|e| {
        let contents = e.parent()?.parent()?;
        let p = contents.join("Info.plist");
        (contents.file_name()? == "Contents" && p.is_file()).then_some(p)
    });
    if let Some(p) = &plist {
        let ps = p.to_string_lossy().into_owned();
        for key in [
            "CFBundleIdentifier",
            "CFBundleShortVersionString",
            "CFBundleVersion",
        ] {
            line(
                &format!("app {key}"),
                host_tool("/usr/bin/plutil", &["-extract", key, "raw", "-o", "-", &ps]),
            );
        }
    } else {
        line("app", Some("not running from vmmate.app".into()));
    }
    let engine = crate::engine_from_env(home);
    line("engine", Some(engine.name().to_string()));
    let root = engine.install_root().to_path_buf();
    line(
        "engine bundle",
        root.file_name().map(|n| n.to_string_lossy().into_owned()),
    );
    line(
        "macOS",
        host_tool("/usr/bin/sw_vers", &["-productVersion"]).map(|v| {
            match host_tool("/usr/bin/sw_vers", &["-buildVersion"]) {
                Some(b) => format!("{v} ({b})"),
                None => v,
            }
        }),
    );
    for k in [
        "machdep.cpu.brand_string",
        "hw.model",
        "hw.ncpu",
        "hw.perflevel0.physicalcpu",
        "hw.perflevel1.physicalcpu",
        "hw.memsize",
    ] {
        line(k, host_tool("/usr/sbin/sysctl", &["-n", k]));
    }
    line(
        "rosetta",
        Some(
            if Path::new("/Library/Apple/usr/libexec/oah/libRosettaRuntime").exists() {
                "installed"
            } else {
                "not installed"
            }
            .into(),
        ),
    );
    line("free disk (data folder)", free_bytes(home).map(human));
    // the engine's manifest (its build and patch set), trusted engine file
    if let Some(parent) = root.parent()
        && let Some((m, _)) = read_part(
            parent,
            &root.join("Contents/Resources/vmmate-engine.json"),
            64 * 1024,
            false,
        )
    {
        t.push_str("\nengine manifest (vmmate-engine.json):\n");
        t.push_str(&m);
        t.push('\n');
    }
    t
}

fn free_bytes(p: &Path) -> Option<u64> {
    let c = CString::new(p.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: a zeroed statfs is a valid out buffer.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is NUL-terminated, st a local out buffer.
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail.saturating_mul(st.f_bsize as u64))
}

pub fn human(n: u64) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if f < K {
        format!("{n} B")
    } else if f < K * K {
        format!("{:.1} KiB", f / K)
    } else if f < K * K * K {
        format!("{:.1} MiB", f / K / K)
    } else {
        format!("{:.1} GiB", f / K / K / K)
    }
}

/// The environments' records (`<data>/envs/<id>.json`), newest first: (id, record).
fn env_records(home: &Path) -> Vec<(String, Value)> {
    let envs = home.join("envs");
    let mut out = Vec::new();
    for (_, name) in files_in(home, &envs).into_iter().take(MAX_ENVS) {
        let Some(id) = name.strip_suffix(".json").filter(|i| plain_id(i)) else {
            continue;
        };
        let Some((t, false)) = read_part(home, &envs.join(&name), 64 * 1024, false) else {
            continue;
        };
        if let Ok(v) = serde_json::from_str::<Value>(&t) {
            out.push((id.to_string(), v));
        }
    }
    out
}

fn env_list(src: &Sources, envs: &[(String, Value)]) -> String {
    let home = &src.home;
    let rec_dir = home.join("apps/records");
    let list: Vec<Value> = envs
        .iter()
        .map(|(id, m)| {
            let apps: Vec<Value> =
                read_part(home, &rec_dir.join(format!("{id}.json")), 64 * 1024, false)
                    .and_then(|(t, _)| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|r| r.get("apps").and_then(Value::as_array).cloned())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|a| a.get("name").and_then(Value::as_str).map(|s| json!(s)))
                    .collect();
            let (size, more) = tree_size(&(src.env_dir)(home, id));
            json!({
                "env": id,
                "base": m.get("base"),
                "engine": m.get("engine"),
                "arch": m.get("arch"),
                "created_ms": m.get("created_ms"),
                "agent_created": m.get("agent_created"),
                "apps": apps,
                "size_bytes": size,
                "size_is_at_least": more,
            })
        })
        .collect();
    serde_json::to_string_pretty(&json!({"apps": list})).unwrap_or_default()
}

/// How vmmate runs each app (`profile_explain`), for support: what was matched, what it changes.
/// Bounded: one exe read per app (facts hash at most 64 MiB of it).
fn app_profiles(src: &Sources, envs: &[(String, Value)]) -> (Vec<Value>, bool) {
    let home = &src.home;
    let rec_dir = home.join("apps/records");
    let mut out = vec![];
    for (id, _) in envs {
        let Some((t, _)) = read_part(home, &rec_dir.join(format!("{id}.json")), 64 * 1024, false)
        else {
            continue;
        };
        let rec = serde_json::from_str::<Value>(&t).unwrap_or_default();
        for app in rec["apps"].as_array().into_iter().flatten() {
            let Some(exe) = app["exe"].as_str() else {
                continue;
            };
            if out.len() == MAX_PROFILE_APPS {
                return (out, true);
            }
            let mut v = (src.profile)(home, &(src.env_dir)(home, id), id, exe);
            // the person's arguments may hold tokens the redaction cannot know (`--token=...`):
            // the rule of the run records, wherever they appear (local settings, applied fields,
            // provenance). `env` is the rule's other name for a process environment: here the id.
            drop_secrets(&mut v);
            v["env"] = json!(id);
            v["app"] = app["name"].clone();
            out.push(v);
        }
    }
    (out, false)
}

/// Everything [`Collected`] holds, from `src`, redacted by `r`.
pub fn collect(src: &Sources, r: &Redactor) -> Collected {
    let home = &src.home;
    let mut c = Collected::default();
    let add = |c: &mut Collected, name: String, desc: String, text: String, cut: bool| {
        c.push(Item {
            name: safe_name(&r.apply(&name)),
            description: r.apply(&desc),
            text: r.apply(&text),
            truncated: cut,
        });
    };
    let versions = src.versions.clone().unwrap_or_else(|| versions_text(home));
    add(
        &mut c,
        "versions.txt".into(),
        "VMMate, engine, macOS and chip versions; free disk".into(),
        versions,
        false,
    );
    let envs = env_records(home);
    add(
        &mut c,
        "apps.json".into(),
        format!(
            "{} installed apps: ids, app names, sizes (none of their files)",
            envs.len()
        ),
        env_list(src, &envs),
        false,
    );
    let (profiles, cut) = app_profiles(src, &envs);
    add(
        &mut c,
        "app-profiles.json".into(),
        format!("How VMMate runs each of {} apps", profiles.len()),
        serde_json::to_string_pretty(&json!({"profiles": profiles})).unwrap_or_default(),
        cut,
    );

    // Windows crash reports of every environment, newest first.
    let mut win: Vec<(u64, String, PathBuf)> = Vec::new();
    for (id, _) in &envs {
        let dir = (src.env_dir)(home, id).join(crate::crash::GUEST_DIR);
        if !dir.starts_with(home) {
            continue;
        }
        for (t, n) in files_in(home, &dir) {
            win.push((t, id.clone(), dir.join(n)));
        }
    }
    win.sort_by_key(|w| std::cmp::Reverse(w.0));
    let mut sigs: Vec<Value> = Vec::new();
    for (_, id, p) in win.into_iter().take(MAX_WIN_CRASHES) {
        let Some((text, cut)) = read_part(home, &p, FILE_CAP, false) else {
            continue;
        };
        let n = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if src.crash_sig {
            let (s, k) = crate::crash::signature(&text);
            sigs.push(json!({"app": id, "report": n, "signature": s, "known": k}));
        }
        add(
            &mut c,
            format!("windows-crash-{id}-{n}"),
            format!("Windows crash report of app {id}"),
            text,
            cut,
        );
    }

    if src.crash_sig {
        add(
            &mut c,
            "crash-signatures.json".into(),
            format!(
                "Signatures of the {} Windows crash reports above (grouping keys; computed on this Mac)",
                sigs.len()
            ),
            serde_json::to_string_pretty(&json!({"signatures": sigs})).unwrap_or_default(),
            false,
        );
    }

    // macOS crash reports of vmmate's processes.
    let since = crate::run::now_ms().saturating_sub(MAC_CRASH_DAYS * 24 * 3600 * 1000);
    let mut mac = crate::maccrash::ours_since(&src.mac_dirs, since);
    mac.reverse(); // newest first
    let mut n_mac = 0;
    for (_, p) in mac {
        if n_mac >= MAX_MAC_CRASHES {
            break;
        }
        let Some(root) = p.parent() else { continue };
        let Some((full, _)) = read_part(root, &p, MAC_PARSE_CAP, false) else {
            continue;
        };
        let Some((h, b)) = crate::maccrash::parse_ips(&full) else {
            continue;
        };
        let full = drop_ips_ids(&full);
        if !crate::maccrash::report_is_ours(&h, &b) {
            continue;
        }
        n_mac += 1;
        let summary =
            serde_json::to_string_pretty(&crate::maccrash::summarize(&h, &b)).unwrap_or_default();
        let budget = (FILE_CAP as usize).saturating_sub(summary.len() + 16);
        let cut = full.len() > budget;
        let mut end = budget.min(full.len());
        while !full.is_char_boundary(end) {
            end -= 1;
        }
        let mut text = format!("{summary}\n----\n{}", &full[..end]);
        if cut {
            text.push_str("\n[… cut]\n");
        }
        let n = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        add(
            &mut c,
            format!("mac-crash-{n}.txt"),
            "macOS crash report of a VMMate process".into(),
            text,
            cut,
        );
    }

    // The resident controller's log (its end).
    if let Some((text, cut)) = read_part(home, &home.join("run/controller.log"), FILE_CAP, true) {
        add(
            &mut c,
            "controller.log".into(),
            "the resident controller's log (its newest part)".into(),
            text,
            cut,
        );
    }
    let hc = home.join("logs/host-crashes");
    for (_, n) in files_in(home, &hc).into_iter().take(MAX_HOST_CRASHES) {
        if let Some((text, cut)) = read_part(home, &hc.join(&n), FILE_CAP, false) {
            add(
                &mut c,
                format!("host-crash-{n}"),
                "a VMMate host process's crash report".into(),
                text,
                cut,
            );
        }
    }

    // The newest run records: recipe runs (`runs/<id>/run.json`), app runs (`record/run.json`).
    let runs = home.join("runs");
    let mut recs: Vec<(u64, String, PathBuf)> = Vec::new();
    if let Ok(fd) = crate::guestfs::open_dir(home, &runs)
        && let Ok(names) = crate::guestfs::list_at_max(&fd, &runs, MAX_NAMES)
    {
        for n in names {
            let Ok(id) = n.into_string() else { continue };
            if !plain_id(&id) {
                continue;
            }
            for rel in ["run.json", "record/run.json"] {
                let p = runs.join(&id).join(rel);
                if let Ok(m) = std::fs::symlink_metadata(&p)
                    && m.is_file()
                {
                    let t = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_millis() as u64);
                    recs.push((t, id.clone(), p));
                }
            }
        }
    }
    recs.sort_by_key(|r| std::cmp::Reverse(r.0));
    for (_, id, p) in recs.into_iter().take(MAX_RUNS) {
        let Some((t, cut)) = read_part(home, &p, FILE_CAP, false) else {
            continue;
        };
        let text = match serde_json::from_str::<Value>(&t) {
            Ok(mut v) => {
                drop_secrets(&mut v);
                serde_json::to_string_pretty(&v).unwrap_or_default()
            }
            // a cut or broken record cannot be cleaned of its secrets: left out
            Err(_) => {
                c.skipped
                    .push(format!("run-{id}.json (too large or not JSON)"));
                continue;
            }
        };
        add(
            &mut c,
            format!("run-{id}.json"),
            format!("run record {id}"),
            text,
            cut,
        );
    }
    c
}

// ---- Output ----

/// The item list: one line per item (name, size, description), then what was left out.
pub fn listing(c: &Collected) -> String {
    let mut s = format!(
        "{} items, {} in all. Nothing is sent anywhere.\n",
        c.items.len(),
        human(c.total())
    );
    for i in &c.items {
        s.push_str(&format!(
            "  {}  {}  {}{}\n",
            i.name,
            human(i.text.len() as u64),
            i.description,
            if i.truncated { " (cut)" } else { "" }
        ));
    }
    if !c.skipped.is_empty() {
        s.push_str(&format!(
            "Left out (size limit): {}\n",
            c.skipped.join(", ")
        ));
    }
    s.push_str(NEVER);
    s.push('\n');
    s
}

pub fn preview_json(c: &Collected) -> Value {
    let mut text = String::new();
    for i in &c.items {
        text.push_str(&format!("===== {} =====\n{}\n", i.name, i.text));
    }
    json!({
        "items": c.items.iter().map(|i| json!({
            "name": i.name,
            "size": i.text.len(),
            "description": i.description,
            "truncated": i.truncated,
        })).collect::<Vec<_>>(),
        "total": c.total(),
        "skipped": c.skipped,
        "never": NEVER,
        "listing": listing(c),
        "text": text,
    })
}

/// `<UTC>` as `YYYYMMDD-HHMMSSZ`.
fn utc_stamp(secs: i64) -> String {
    // SAFETY: a zeroed tm is a valid out buffer.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t: libc::time_t = secs;
    // SAFETY: both pointers are valid for the call.
    unsafe { libc::gmtime_r(&t, &mut tm) };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// The last preview, kept so that Save writes exactly what the person saw (`<home>/diagnostics/`).
const PREVIEW_FILE: &str = ".preview.json";
/// A kept preview older than this is collected again on Save.
const PREVIEW_MAX_AGE_S: u64 = 3600;

/// Keep `c` as the last preview (0600, written fresh, no link followed).
pub fn keep_preview(home: &Path, c: &Collected) -> Result<(), String> {
    use std::io::Write as _;
    let dir = diag_dir(home)?;
    let v = json!({
        "items": c.items.iter().map(|i| json!({"name": i.name, "description": i.description,
            "text": i.text, "truncated": i.truncated})).collect::<Vec<_>>(),
        "skipped": c.skipped,
    });
    let tmp = dir.join(format!("{PREVIEW_FILE}.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(v.to_string().as_bytes()))
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, dir.join(PREVIEW_FILE)).map_err(|e| format!("keep the preview: {e}"))
}

/// The last preview (taken: removed), if one younger than [`PREVIEW_MAX_AGE_S`] is kept.
pub fn take_preview(home: &Path) -> Option<Collected> {
    let dir = diag_dir(home).ok()?;
    let p = dir.join(PREVIEW_FILE);
    let m = std::fs::symlink_metadata(&p).ok()?;
    let fresh = m.is_file()
        && m.modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|a| a.as_secs() < PREVIEW_MAX_AGE_S);
    let t = fresh
        .then(|| crate::guestfs::read_capped(&dir, &p, 4 * TOTAL_CAP).ok())
        .flatten();
    let _ = std::fs::remove_file(&p);
    let v: Value = serde_json::from_slice(&t?).ok()?;
    let items = v["items"]
        .as_array()?
        .iter()
        .map(|i| {
            Some(Item {
                name: i["name"].as_str()?.to_string(),
                description: i["description"].as_str()?.to_string(),
                text: i["text"].as_str()?.to_string(),
                truncated: i["truncated"].as_bool()?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    // names were checked when collected; again here (they become file names)
    if items
        .iter()
        .any(|i| i.name.is_empty() || i.name.contains('/') || i.name.starts_with('.'))
    {
        return None;
    }
    let skipped = v["skipped"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some(Collected { items, skipped })
}

/// `<data>/diagnostics`, made 0700 if missing; a link or anything not a directory of ours is
/// refused.
fn diag_dir(home: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::MetadataExt;
    let d = home.join(DIR);
    match std::fs::symlink_metadata(&d) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&d)
            .map_err(|e| format!("couldn't create {}: {e}", d.display()))?,
        Err(e) => return Err(format!("{}: {e}", d.display())),
        Ok(_) => {}
    }
    let m = std::fs::symlink_metadata(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    // SAFETY: getuid has no preconditions.
    if !m.file_type().is_dir() || m.uid() != unsafe { libc::getuid() } {
        return Err(format!(
            "{} is not a folder of yours (a link?); not writing there",
            d.display()
        ));
    }
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", d.display()))?;
    Ok(d)
}

fn write_new(p: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(p)
        .map_err(|e| format!("couldn't write {}: {e}", p.display()))?;
    f.write_all(bytes)
        .map_err(|e| format!("couldn't write {}: {e}", p.display()))
}

/// Remove saved diagnostics past the newest `KEEP_SAVED` (our names only; a link is removed
/// itself, never followed).
fn prune_saved(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut stamps: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|n| {
            let s = n.strip_prefix(PREFIX)?;
            Some(s.strip_suffix(".zip").unwrap_or(s).to_string())
        })
        .collect();
    stamps.sort();
    stamps.dedup();
    let old = stamps.len().saturating_sub(KEEP_SAVED);
    for s in &stamps[..old] {
        let d = dir.join(format!("{PREFIX}{s}"));
        if std::fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir()) {
            let _ = std::fs::remove_dir_all(&d);
        } else {
            let _ = std::fs::remove_file(&d);
        }
        let _ = std::fs::remove_file(dir.join(format!("{PREFIX}{s}.zip")));
    }
}

/// Write `c` into a new folder below `<home>/diagnostics` and zip it: (folder, zip).
pub fn save_to(home: &Path, c: &Collected, now_s: i64) -> Result<(PathBuf, PathBuf), String> {
    let dir = diag_dir(home)?;
    prune_saved(&dir);
    let base = format!("{PREFIX}{}", utc_stamp(now_s));
    let mut name = base.clone();
    let mut n = 2;
    let folder = loop {
        let f = dir.join(&name);
        match std::fs::DirBuilder::new().mode(0o700).create(&f) {
            Ok(()) => break f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => {
                name = format!("{base}-{n}");
                n += 1;
            }
            Err(e) => return Err(format!("couldn't create {}: {e}", f.display())),
        }
    };
    write_new(&folder.join("README.txt"), listing(c).as_bytes())?;
    for i in &c.items {
        write_new(&folder.join(safe_name(&i.name)), i.text.as_bytes())?;
    }
    let zip = dir.join(format!("{name}.zip"));
    let made = zip_folder(&folder, &zip);
    if !made {
        let _ = std::fs::remove_file(&zip);
        return Err(format!("couldn't zip {}", folder.display()));
    }
    std::fs::set_permissions(&zip, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", zip.display()))?;
    Ok((folder, zip))
}

#[allow(
    clippy::disallowed_methods,
    reason = "Apple's ditto on the host zips a folder the controller just wrote; never an engine process"
)]
fn zip_folder(folder: &Path, zip: &Path) -> bool {
    if std::fs::symlink_metadata(zip).is_ok() {
        return false;
    }
    crate::policy::clean_signal_mask(&mut std::process::Command::new("/usr/bin/ditto"))
        .args(["-c", "-k", "--keepParent"])
        .arg(folder)
        .arg(zip)
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
        && std::fs::symlink_metadata(zip).is_ok_and(|m| m.is_file())
}

const USAGE: &str = "usage: vmmate diagnostics [--json] preview|save\n  preview  list what would be collected, and the collected (redacted) text\n  save     write the last preview (of the past hour; else collect now) to <data folder>/diagnostics/vmmate-diagnostics-<UTC time>/ and a .zip of it\nNothing is ever uploaded.";

/// `vmmate diagnostics [--json] preview|save`.
pub fn cli(home: &Path, args: &[String]) -> u8 {
    let json = args.iter().any(|a| a == "--json");
    let rest: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| *a != "--json")
        .collect();
    let what = match rest.as_slice() {
        [w @ ("preview" | "save")] => *w,
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    let src = Sources::host(home);
    // Save writes the last preview exactly as shown (collected again only without a recent one)
    let kept = (what == "save").then(|| take_preview(&src.home)).flatten();
    let previewed = kept.is_some();
    let c = kept.unwrap_or_else(|| collect(&src, &Redactor::from_host(&src.home)));
    if what == "preview" {
        if let Err(e) = keep_preview(&src.home, &c) {
            eprintln!("vmmate diagnostics: {e} (Save will collect again)");
        }
        if json {
            println!("{}", preview_json(&c));
        } else {
            print!("{}", listing(&c));
            for i in &c.items {
                println!("\n===== {} =====\n{}", i.name, i.text);
            }
        }
        return 0;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    match save_to(&src.home, &c, now) {
        Ok((folder, zip)) => {
            if json {
                println!(
                    "{}",
                    json!({"folder": folder, "zip": zip, "items": c.items.len(), "total": c.total(), "previewed": previewed})
                );
            } else {
                println!("{}", zip.display());
                println!("(folder: {})", folder.display());
            }
            0
        }
        Err(e) => {
            if json {
                println!("{}", json!({"error": e}));
            } else {
                eprintln!("vmmate diagnostics: {e}");
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-diag-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    fn prefixes(home: &Path, id: &str) -> PathBuf {
        home.join("prefixes").join(id)
    }

    fn src(home: &Path, mac: Vec<PathBuf>) -> Sources {
        Sources {
            home: home.to_path_buf(),
            env_dir: prefixes,
            mac_dirs: mac,
            versions: Some("VMMate controller: test\n".into()),
            profile: |_, _, env, exe| {
                json!({"env": env, "exe": exe, "fields": {"args": {"value": ["--user=PROFTOKEN"]}},
                       "local": {"settings": {"args": ["--token=PROFTOKEN"], "d3d11": "wine"}}})
            },
            crash_sig: false,
        }
    }

    /// With the switch, the collected Windows reports' signatures are listed (no file without it).
    #[test]
    fn crash_signatures_are_listed_with_the_switch() {
        let home = tmp("sigs");
        std::fs::create_dir_all(home.join("envs")).unwrap();
        std::fs::write(home.join("envs/e1.json"), r#"{"id":"e1"}"#).unwrap();
        let crashes = prefixes(&home, "e1").join(crate::crash::GUEST_DIR);
        std::fs::create_dir_all(&crashes).unwrap();
        std::fs::write(
            crashes.join("1-2-app.exe.txt"),
            "vmmate crash report\nProcess: 2 C:\\app.exe\nRun: -\nUnhandled exception: page fault on read access to 0x00000002 in 32-bit code (0x00401234).\nBacktrace:\n=>0 0x00401234 in app (+0x1234) (0x0019f000)\n",
        )
        .unwrap();
        std::fs::write(crashes.join("3-4-x.exe.txt"), "boom").unwrap();
        let r = Redactor::new(&[], &[]);
        let off = collect(&src(&home, vec![]), &r);
        assert!(!off.items.iter().any(|i| i.name == "crash-signatures.json"));
        let on = collect(
            &Sources {
                crash_sig: true,
                ..src(&home, vec![])
            },
            &r,
        );
        let item = on
            .items
            .iter()
            .find(|i| i.name == "crash-signatures.json")
            .expect("the list");
        let v: Value = serde_json::from_str(&item.text).unwrap();
        let rows = v["signatures"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        let row = rows
            .iter()
            .find(|x| x["report"] == "1-2-app.exe.txt")
            .unwrap();
        assert_eq!(row["app"], "e1");
        assert_eq!(
            row["signature"]["key"],
            "windows|access_violation:read:null|app+0x1234"
        );
        assert!(rows.iter().any(|x| x["signature"].is_null()));
        assert_eq!(off.items.len() + 1, on.items.len());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn redaction_of_free_text_secrets_users_ipv6_mac_and_ips_ids() {
        let r = Redactor::new(&[], &[]);
        assert_eq!(
            r.apply("at /Users/anna/x and /Users/Shared/y; Authorization: Bearer abc.def; url?token=s3cr3t&x=1; run -password hunter2 -v; password: pw1"),
            "at /Users/<user>/x and /Users/Shared/y; Authorization: Bearer <left out>; url?token=<left out>&x=1; run -password <left out> -v; password: <left out>"
        );
        assert_eq!(
            r.apply("mac a4:83:e7:01:02:03 v6 fe80::1c2b:3d4e:5f60:7a8b and 2a02:8108:1:2:3:4:5:6, ::1 at 12:34:56"),
            "mac <mac> v6 <ip> and <ip>, ::1 at 12:34:56"
        );
        let ips = "{\"crashReporterKey\" : \"ABCD-1\",\n\"sleepWakeUUID\":\"u2\", \"bootSessionUUID\" : \"u3\", \"x\" : \"keep\"}";
        let d = drop_ips_ids(ips);
        assert!(
            !d.contains("ABCD-1") && !d.contains("u2") && !d.contains("u3") && d.contains("keep"),
            "{d}"
        );
    }

    #[test]
    fn redaction_second_review_gaps() {
        let r = Redactor::new(&[], &[]);
        assert_eq!(
            r.apply("/users/Anna/x /USERS/shared/y; Authorization: Basic dXNlcjpwdw==; token = abc; secret : def"),
            "/users/<user>/x /USERS/shared/y; Authorization: Basic <left out>; token = <left out>; secret : <left out>"
        );
        assert_eq!(
            r.apply("arp 0:1c:42:a:b:c peer ::ffff:192.168.1.10 port; at 12:34:56"),
            "arp <mac> peer <ip> port; at 12:34:56"
        );
    }

    #[test]
    fn save_writes_the_kept_preview() {
        let home = tmp("keep");
        let c = Collected {
            items: vec![Item {
                name: "a.txt".into(),
                description: "d".into(),
                text: "seen".into(),
                truncated: false,
            }],
            skipped: vec!["b".into()],
        };
        keep_preview(&home, &c).unwrap();
        assert_eq!(take_preview(&home), Some(c));
        // taken: gone
        assert_eq!(take_preview(&home), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn redaction_replaces_emails_and_ip_addresses() {
        let r = Redactor::new(&[], &[]);
        assert_eq!(
            r.apply("mail a.b+c@example.co.uk, peer 192.168.1.20:443 and 8.8.8.8; local 127.0.0.1, 0.0.0.0; build 10.0.22621.1 v1.2.3 x@y"),
            "mail <email>, peer <ip>:443 and <ip>; local 127.0.0.1, 0.0.0.0; build 10.0.22621.1 v1.2.3 x@y"
        );
    }

    #[test]
    fn redaction_replaces_paths_and_whole_word_names() {
        let r = Redactor::new(
            &[
                ("/Users/anna".into(), "<home>"),
                ("/Users/anna/.vmmate".into(), "<data>"),
            ],
            &[
                ("anna".into(), "<user>"),
                ("Anna's MacBook Pro".into(), "<computer>"),
                ("Annas-MacBook-Pro".into(), "<computer>"),
            ],
        );
        let t = "open /Users/anna/.vmmate/run x; /users/ANNA/Desktop; by anna@Annas-MacBook-Pro.local on Anna's MacBook Pro; annax stays";
        assert_eq!(
            r.apply(t),
            "open <data>/run x; <home>/Desktop; by <user>@<computer>.local on <computer>; annax stays"
        );
        // non-ASCII text around a hit stays intact
        assert_eq!(r.apply("é anna ü"), "é <user> ü");
        assert_eq!(Redactor::new(&[], &[]).apply("same"), "same");
    }

    #[test]
    fn names_are_safe() {
        assert_eq!(safe_name("../a b/c.txt"), "_a_b_c.txt");
        assert_eq!(safe_name(".."), "_");
        assert_eq!(safe_name("x").len(), 1);
        assert_eq!(safe_name(&"a".repeat(500)).len(), 120);
    }

    #[test]
    fn json_secrets_are_left_out() {
        let mut v = json!({"args": ["a"], "env": {"K": "v"}, "x": {"api_token": "t", "ok": 1}, "serial": "HQ1"});
        drop_secrets(&mut v);
        assert_eq!(v["env"], "<left out>");
        assert_eq!(v["x"]["api_token"], "<left out>");
        assert_eq!(v["x"]["ok"], 1);
        assert_eq!(v["serial"], "<left out>");
        // run-record arguments can carry anything typed: left out
        assert_eq!(v["args"], "<left out>");
    }

    /// The crash folder of an environment is collected, the rest of drive_c never; links are
    /// never followed; logs keep their end; runs are read by plain id only.
    #[test]
    fn collects_only_the_allowed_files() {
        let home = tmp("collect");
        let outside = tmp("outside");
        std::fs::write(outside.join("secret.txt"), "PERSONAL").unwrap();
        // an environment with a crash report, a hive and a document
        std::fs::create_dir_all(home.join("envs")).unwrap();
        std::fs::write(
            home.join("envs/e1.json"),
            r#"{"id":"e1","base":"win64","engine":"openwine","dir":"/x","created_ms":1}"#,
        )
        .unwrap();
        let pre = prefixes(&home, "e1");
        let crashes = pre.join(crate::crash::GUEST_DIR);
        std::fs::create_dir_all(&crashes).unwrap();
        std::fs::write(
            crashes.join("1-2-app.exe.txt"),
            "Process: 2 C:\\app.exe\nboom",
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), crashes.join("link.txt")).unwrap();
        std::fs::write(pre.join("system.reg"), "HIVE").unwrap();
        std::fs::create_dir_all(pre.join("drive_c/users/me/Documents")).unwrap();
        std::fs::write(pre.join("drive_c/users/me/Documents/d.txt"), "PERSONAL").unwrap();
        std::fs::create_dir_all(home.join("apps/records")).unwrap();
        std::fs::write(
            home.join("apps/records/e1.json"),
            r#"{"env":"e1","apps":[{"name":"PuTTY","exe":"C:\\p.exe"}]}"#,
        )
        .unwrap();
        // an environment whose prefix is a link elsewhere: its crash folder is not read
        std::fs::write(home.join("envs/e2.json"), r#"{"id":"e2"}"#).unwrap();
        std::fs::create_dir_all(outside.join(crate::crash::GUEST_DIR)).unwrap();
        std::fs::write(
            outside.join(crate::crash::GUEST_DIR).join("x.txt"),
            "PERSONAL",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, prefixes(&home, "e2")).unwrap();
        // the controller log, bigger than the cap
        std::fs::create_dir_all(home.join("run")).unwrap();
        let mut log = "old line\n".repeat(40_000);
        log.push_str("NEWEST\n");
        std::fs::write(home.join("run/controller.log"), &log).unwrap();
        // runs: one recipe, one app run, one bad id
        std::fs::create_dir_all(home.join("runs/recipe-1")).unwrap();
        std::fs::write(
            home.join("runs/recipe-1/run.json"),
            r#"{"run_id":"recipe-1","env":{"T":"x"}}"#,
        )
        .unwrap();
        std::fs::write(home.join("runs/recipe-1/FAILED.vmset"), "DEVICE").unwrap();
        std::fs::create_dir_all(home.join("runs/2-ab/record")).unwrap();
        std::fs::write(home.join("runs/2-ab/record/run.json"), r#"{"id":"2-ab"}"#).unwrap();
        std::fs::create_dir_all(home.join("runs/b d")).unwrap();
        std::fs::write(home.join("runs/b d/run.json"), "{}").unwrap();

        let r = Redactor::new(&[(home.to_string_lossy().into_owned(), "<data>")], &[]);
        let c = collect(&src(&home, vec![]), &r);
        let names: Vec<&str> = c.items.iter().map(|i| i.name.as_str()).collect();
        assert!(names.contains(&"versions.txt"));
        assert!(names.contains(&"apps.json"));
        assert!(
            names.contains(&"windows-crash-e1-1-2-app.exe.txt"),
            "{names:?}"
        );
        assert!(names.contains(&"controller.log"));
        assert!(names.contains(&"run-recipe-1.json"));
        assert!(names.contains(&"run-2-ab.json"));
        assert_eq!(names.len(), 7, "{names:?}");
        let all: String = c.items.iter().map(|i| i.text.as_str()).collect();
        assert!(!all.contains("PERSONAL") && !all.contains("HIVE") && !all.contains("DEVICE"));
        assert!(!all.contains(&*home.to_string_lossy()));
        let envs = c.items.iter().find(|i| i.name == "apps.json").unwrap();
        assert!(envs.text.contains("PuTTY") && envs.text.contains("\"e2\""));
        assert!(!envs.text.contains("\"/x\""), "the env's dir is not listed");
        // each app says how vmmate runs it (a program without an exe in its record is skipped)
        let prof = c
            .items
            .iter()
            .find(|i| i.name == "app-profiles.json")
            .unwrap();
        assert!(
            prof.text.contains("PuTTY") && prof.text.contains("\"fields\""),
            "{}",
            prof.text
        );
        // the arguments are left out wherever they appear, the rest stays
        assert!(!prof.text.contains("PROFTOKEN"), "{}", prof.text);
        assert!(prof.text.contains("<left out>") && prof.text.contains("\"d3d11\""));
        assert!(prof.text.contains("\"env\": \"e"), "{}", prof.text);
        let log = c.items.iter().find(|i| i.name == "controller.log").unwrap();
        assert!(
            log.truncated && log.text.contains("NEWEST") && log.text.len() as u64 <= FILE_CAP + 64
        );
        let run = c
            .items
            .iter()
            .find(|i| i.name == "run-recipe-1.json")
            .unwrap();
        assert!(run.text.contains("<left out>") && !run.text.contains("\"T\""));
        assert!(c.total() <= TOTAL_CAP);

        // save: a 0700 folder of 0600 files and a zip
        let (folder, zip) = save_to(&home, &c, 1_793_700_000).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&home.join(DIR)), 0o700);
        assert_eq!(mode(&folder.join("controller.log")), 0o600);
        assert_eq!(mode(&zip), 0o600);
        assert!(folder.join("README.txt").is_file());
        assert!(
            folder
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("vmmate-diagnostics-2026")
        );
        // a second save the same second gets its own folder
        let (f2, z2) = save_to(&home, &c, 1_793_700_000).unwrap();
        assert_ne!(f2, folder);
        assert_ne!(z2, zip);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn the_total_is_capped() {
        let mut c = Collected::default();
        for i in 0..40 {
            c.push(Item {
                name: format!("f{i}.txt"),
                description: String::new(),
                text: "x".repeat(FILE_CAP as usize),
                truncated: false,
            });
        }
        assert!(c.total() <= TOTAL_CAP);
        assert_eq!(c.items.len(), (TOTAL_CAP / FILE_CAP) as usize);
        assert_eq!(c.skipped.len(), 40 - c.items.len());
        // same names get their own
        let mut d = Collected::default();
        for _ in 0..2 {
            d.push(Item {
                name: "a.txt".into(),
                description: String::new(),
                text: String::new(),
                truncated: false,
            });
        }
        assert_eq!(d.items[1].name, "a-2.txt");
    }

    #[test]
    fn a_linked_diagnostics_folder_is_refused() {
        let home = tmp("link");
        let other = tmp("link-target");
        std::os::unix::fs::symlink(&other, home.join(DIR)).unwrap();
        assert!(save_to(&home, &Collected::default(), 0).is_err());
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn old_saves_are_pruned() {
        let home = tmp("prune");
        let d = home.join(DIR);
        std::fs::create_dir_all(&d).unwrap();
        for i in 0..8 {
            std::fs::create_dir(d.join(format!("{PREFIX}2026010{i}-000000Z"))).unwrap();
            std::fs::write(d.join(format!("{PREFIX}2026010{i}-000000Z.zip")), "z").unwrap();
        }
        std::fs::write(d.join("other.txt"), "keep").unwrap();
        prune_saved(&d);
        let left = std::fs::read_dir(&d).unwrap().count();
        assert_eq!(left, KEEP_SAVED * 2 + 1);
        assert!(d.join("other.txt").exists());
        assert!(d.join(format!("{PREFIX}20260107-000000Z")).exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn stamps_are_utc() {
        assert_eq!(utc_stamp(0), "19700101-000000Z");
        assert_eq!(utc_stamp(1_793_700_000), "20261103-100000Z");
    }

    #[test]
    fn usage_errors() {
        let home = tmp("usage");
        assert_eq!(cli(&home, &[]), 2);
        assert_eq!(cli(&home, &["upload".into()]), 2);
        let _ = std::fs::remove_dir_all(&home);
    }
}
