//! The Windows exit code of a program the controller started.
//!
//! A Wine process ends with `exit(get_unix_exit_code(status))` (ntdll/unix/thread.c), so its
//! Unix wait status keeps only the low 8 bits of the NT exit code: 1627 (ERROR_FUNCTION_FAILED)
//! reads as 91, 3010 (ERROR_SUCCESS_REBOOT_REQUIRED) as 194, 0xC0000005 as 5, and a code whose
//! low byte is 0 (but is not 0) as 1. The full code lives only in the wineserver
//! (`process->exit_code`, every way a process ends: ExitProcess, an unhandled exception, the
//! last thread's exit, TerminateProcess from another process).
//!
//! The engine's wineserver (CrossOver's sources) writes it out: with `CX_WINE_USAGE_LOGFILE` (an
//! absolute path) in its environment, `process_killed` appends
//! `exit <code hex> <seconds> [p<unix pid>] <prefix inode> <main image NT name> <appid>` for
//! every process that is not a system process (the pid field: engine lane patch
//! `server-exit-log-nofollow-pid`, which also opens the file with O_NOFOLLOW and writes only to a
//! regular file with one link owned by the server's user).
//!
//! Where the log lives (review exitcode1 F1): the wineserver runs in the environment's sandbox
//! instance, under the same profile as every guest process, so no rule can let it write a file
//! the guest cannot. The log is therefore `<home>/run/exits/<env>.log` ([`prepare`]): a
//! directory only the controller writes; the controller makes the file, and the profile allows
//! the environment only `file-write-data` on that one path (policy.rs `exit_log`): the server's
//! open of the existing file works, but nothing in the environment can create, rename, remove or
//! link anything there, so the path cannot be pointed at a host file. Guests can still append to
//! (or truncate) it: they can fake the reported exit code of their own programs, which they
//! control anyway (review F4, accepted), never more than a status whose low byte the kernel
//! vouches for.
//!
//! A run marks the log before its spawn and, once its program has exited, picks the line written
//! since ([`pick`]): the line of its Unix pid (exact), else the line naming its image, else (an
//! engine without the pid field whose server does not know image names) nameless lines by status
//! alone, only after the whole settle window and only when they all agree. No line leaves the
//! 8-bit status, said so by [`Outcome::source`]. Status 0 needs no line: only NT 0 gives it.

use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::{Duration, Instant};

/// The wineserver's process-exit log (absolute path).
pub const LOG_ENV: &str = "CX_WINE_USAGE_LOGFILE";
/// The last field of every line (the server's `--unknown--` without it).
pub const APPID_ENV: &str = "CX_BOTTLE_CREATOR_APPID";
pub const APPID: &str = "vmmate";
/// Most the controller reads of the log per run.
pub const MAX_READ: u64 = 1 << 20;
/// A log longer than this is rotated at the next mark.
pub const ROTATE_AT: u64 = 4 << 20;
/// How long a nonzero exit waits for the server's line (it writes when it sees the process's
/// last thread go, usually within a millisecond or two of the Unix exit).
pub const SETTLE: Duration = Duration::from_millis(500);

/// The controller-owned directory of every environment's log (under the vmmate home).
fn exits_dir(home: &Path) -> PathBuf {
    home.join("run").join("exits")
}

/// The exit log of the environment in `env_dir` (named after its directory).
pub fn log_path(home: &Path, env_dir: &Path) -> Option<PathBuf> {
    let mut name = env_dir.file_name()?.to_os_string();
    name.push(".log");
    Some(exits_dir(home).join(name))
}

fn sibling(log: &Path, suffix: &str) -> PathBuf {
    let mut p = log.as_os_str().to_os_string();
    p.push(suffix);
    PathBuf::from(p)
}

fn old_path(log: &Path) -> PathBuf {
    sibling(log, ".old")
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// `d` exists as a real directory of ours (made 0700 when missing; never a link).
fn ensure_dir(d: &Path) -> std::io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(d) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let m = std::fs::symlink_metadata(d)?;
    if !m.is_dir() || m.uid() != uid() || m.mode() & 0o022 != 0 {
        return Err(std::io::Error::other(format!(
            "{} is not a private directory of this user",
            d.display()
        )));
    }
    Ok(())
}

/// The log of `env_dir`, ready for a spawn: the directory exists (ours, private) and the file is
/// a regular file of ours with one link (made or replaced here otherwise). None when it cannot
/// be (the spawn then runs without the log: 8-bit statuses).
pub fn prepare(home: &Path, env_dir: &Path) -> Option<PathBuf> {
    let path = log_path(home, env_dir)?;
    ensure_dir(&home.join("run")).ok()?;
    ensure_dir(&exits_dir(home)).ok()?;
    if open_log(&path).is_none() {
        replace(&path).ok()?;
    }
    Some(path)
}

/// Removes an environment's log files (its destroy).
pub fn remove(home: &Path, env_dir: &Path) {
    if let Some(p) = log_path(home, env_dir) {
        for f in [old_path(&p), sibling(&p, ".new"), p] {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// Puts a new empty file at `log` in one step (the server may write at any moment, and inside
/// the sandbox it cannot create the file: a rename-then-create would lose its lines in between):
/// `<log>.new` is made and swapped with `log` (renamex_np RENAME_SWAP); what was there goes to
/// `<log>.old`. A missing `log` takes the new file by a plain rename.
fn replace(log: &Path) -> std::io::Result<()> {
    let new = sibling(log, ".new");
    let _ = std::fs::remove_file(&new);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&new)?;
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other);
    let (cn, cl) = (c(&new)?, c(log)?);
    // SAFETY: two NUL-terminated paths that live across the call.
    if unsafe { libc::renamex_np(cn.as_ptr(), cl.as_ptr(), libc::RENAME_SWAP) } == 0 {
        // `new` now names the previous file (whatever it was: a link is moved, never followed)
        return std::fs::rename(&new, old_path(log));
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ENOENT) {
        // nothing there yet (only the controller writes this directory)
        return std::fs::rename(&new, log);
    }
    let _ = std::fs::remove_file(&new);
    Err(e)
}

/// The variables that make an engine's wineserver log exit codes to `log`.
pub fn engine_env(log: &Path) -> [(&'static str, OsString); 2] {
    [
        (LOG_ENV, log.as_os_str().to_os_string()),
        (APPID_ENV, APPID.into()),
    ]
}

/// The Unix exit status a Wine process ending with NT status `nt` leaves
/// (ntdll/unix/thread.c `get_unix_exit_code`, then the kernel's low 8 bits).
pub fn unix_code_of(nt: u32) -> i32 {
    match (nt, nt & 0xff) {
        (0, _) => 0,
        (_, 0) => 1,
        (_, low) => low as i32,
    }
}

/// ERROR_SUCCESS_REBOOT_REQUIRED (3010) and ERROR_SUCCESS_RESTART_REQUIRED (1641): an
/// installer (MSI, vcredist, most bootstrappers) finished and asks for a reboot.
pub fn is_reboot_success(code: i64) -> bool {
    code == 3010 || code == 1641
}

/// One line of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub code: u32,
    /// The process's Unix pid (engines with the lane patch; None before it).
    pub pid: Option<u32>,
    /// The main image's NT name (`\??\C:\windows\system32\cmd.exe`); empty when unknown.
    pub image: String,
}

/// `exit <hex> <secs> [p<pid>] <inode> <image...> <appid>`; the image may hold spaces (or be
/// empty), the appid is the last field.
pub fn parse_line(line: &str) -> Option<Line> {
    let rest = line
        .strip_suffix('\r')
        .unwrap_or(line)
        .strip_prefix("exit ")?;
    let (code, rest) = rest.split_once(' ')?;
    let code = u32::from_str_radix(code, 16).ok()?;
    let (secs, rest) = rest.split_once(' ')?;
    secs.parse::<u64>().ok()?;
    let (mut field, mut rest) = rest.split_once(' ')?;
    let mut pid = None;
    if let Some(p) = field.strip_prefix('p') {
        pid = Some(p.parse::<u32>().ok()?);
        (field, rest) = rest.split_once(' ')?;
    }
    field.parse::<u64>().ok()?;
    let (image, _appid) = rest.rsplit_once(' ')?;
    Some(Line {
        code,
        pid,
        image: image.to_string(),
    })
}

/// A Windows or Unix path's last component, lower case, without `.exe`.
fn stem(p: &str) -> String {
    let base = p.rsplit(['\\', '/']).next().unwrap_or(p).to_lowercase();
    match base.strip_suffix(".exe") {
        Some(s) => s.to_string(),
        None => base,
    }
}

/// What the log says about one program's exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// Its own line: by its Unix pid, or by its image name.
    Exact(u32),
    /// Nameless lines without a pid that all give this code: right only if no other process
    /// with the same status ends later (taken at the end of the settle window).
    Agreed(u32),
    /// Nameless lines with that status but different codes.
    Conflict,
    Nothing,
}

/// The NT code of program `exe` (Unix pid `pid` when known), which ended with Unix status
/// `unix`, from the lines in `text` (every candidate's code must give that status):
/// 1. the last line with its pid;
/// 2. the last line naming its image;
/// 3. lines with no image name: by the status alone, only those without a pid field unless the
///    program's pid is unknown (a line with another pid is another process), and only when they
///    all have the same code.
pub fn pick(text: &str, exe: &str, unix: i32, pid: Option<u32>) -> Found {
    let want = stem(exe);
    let (mut by_pid, mut named) = (None, None);
    let mut nameless = Found::Nothing;
    for l in text.lines().filter_map(parse_line) {
        if unix_code_of(l.code) != unix {
            continue;
        }
        if pid.is_some() && l.pid == pid {
            by_pid = Some(l.code);
        } else if !l.image.is_empty() {
            if stem(&l.image) == want && (l.pid.is_none() || pid.is_none()) {
                named = Some(l.code);
            }
        } else if l.pid.is_none() || pid.is_none() {
            nameless = match nameless {
                Found::Nothing => Found::Agreed(l.code),
                Found::Agreed(c) if c == l.code => Found::Agreed(c),
                _ => Found::Conflict,
            };
        }
    }
    match by_pid.or(named) {
        Some(c) => Found::Exact(c),
        None => nameless,
    }
}

/// The log as it was before a spawn: lines past it are this run's.
#[derive(Debug, Clone)]
pub struct Mark {
    path: PathBuf,
    /// The log file's inode at the mark (None: there was none, or a new one was put there).
    ino: Option<u64>,
    from: u64,
}

/// The log at `path`, only as a regular file of this user with one link, never through a link
/// (review exitcode1 F2: a hard link would let the reader see another file's contents).
fn open_log(path: &Path) -> Option<(File, std::fs::Metadata)> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let m = f.metadata().ok().filter(|m| sane(m, uid()))?;
    Some((f, m))
}

/// A log the controller may trust as its own: a regular file of `owner` with one link.
fn sane(m: &std::fs::Metadata, owner: u32) -> bool {
    m.is_file() && m.nlink() == 1 && m.uid() == owner
}

/// `f` from `from` to its end (from its start when it is shorter: truncated since), at most the
/// last [`MAX_READ`] bytes of that.
fn read_tail(mut f: File, len: u64, from: u64) -> String {
    let from = if from > len { 0 } else { from };
    let from = from.max(len.saturating_sub(MAX_READ));
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(from)).is_err() || f.take(MAX_READ).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

impl Mark {
    /// Marks the log at `path` (the spawner's, [`prepare`]). A log past [`ROTATE_AT`], or one
    /// that is not a regular file of ours with one link (a guest linked it), is replaced by a new
    /// empty one first ([`replace`]: the old one goes to `<log>.old`); a mark taken before that
    /// reads the rest of the old file and all of the new one.
    pub fn at(path: &Path) -> Mark {
        let path = path.to_path_buf();
        let cur = open_log(&path).map(|(_, m)| (m.ino(), m.len()));
        if cur.is_none_or(|(_, len)| len > ROTATE_AT) && replace(&path).is_ok() {
            return Mark {
                path,
                ino: None,
                from: 0,
            };
        }
        Mark {
            path,
            ino: cur.map(|c| c.0),
            from: cur.map_or(0, |c| c.1),
        }
    }

    /// What the log holds past the mark.
    fn read(&self) -> String {
        let cur = open_log(&self.path);
        if let (Some((_, m)), Some(ino)) = (&cur, self.ino)
            && m.ino() == ino
        {
            let (f, m) = cur.expect("matched");
            return read_tail(f, m.len(), self.from);
        }
        // rotated (or created) since the mark: the old file's rest, then all of the new one
        let mut text = match (open_log(&old_path(&self.path)), self.ino) {
            (Some((f, m)), Some(ino)) if m.ino() == ino => read_tail(f, m.len(), self.from),
            _ => String::new(),
        };
        if let Some((f, m)) = cur {
            // (the old file may end mid-line: its rest never joins the new file's first line)
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&read_tail(f, m.len(), 0));
        }
        text
    }

    /// The NT exit code of `exe` (Unix pid `pid`), which ended with Unix status `unix`, waiting
    /// up to `settle` for the server's line. Its own line answers at once; agreeing nameless
    /// lines only once the window is over (a helper ending later with the same status and
    /// another code makes them conflict: None). Status 0 is exact (only NT 0 gives it).
    pub fn resolve(&self, exe: &str, unix: i32, pid: Option<u32>, settle: Duration) -> Option<u32> {
        if unix == 0 {
            return Some(0);
        }
        let deadline = Instant::now() + settle;
        loop {
            let found = pick(&self.read(), exe, unix, pid);
            if let Found::Exact(c) = found {
                return Some(c);
            }
            if Instant::now() >= deadline {
                return match found {
                    Found::Agreed(c) => Some(c),
                    _ => None,
                };
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// How a program ended, as the controller reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// The Windows exit code (0..=u32::MAX; 0xC0000005 is 3221225477), or the 8-bit Unix status
    /// when the full code is unknown; None when a signal ended the process.
    pub code: Option<i64>,
    /// The Unix signal that ended the process (it never reached ExitProcess).
    pub signal: Option<i32>,
    /// "nt": the full Windows code; "unix_low_byte": only its low 8 bits are known;
    /// "signal": killed by `signal`.
    pub source: &'static str,
}

impl Outcome {
    /// `pid`: the program's Unix pid (the spawned child's).
    pub fn of(
        status: ExitStatus,
        mark: Option<&Mark>,
        exe: &str,
        pid: Option<u32>,
        settle: Duration,
    ) -> Outcome {
        match status.code() {
            None => Outcome {
                code: None,
                signal: status.signal(),
                source: "signal",
            },
            Some(u) => match mark.and_then(|m| m.resolve(exe, u, pid, settle)) {
                Some(nt) => Outcome {
                    code: Some(nt as i64),
                    signal: None,
                    source: "nt",
                },
                None => Outcome {
                    code: Some(u as i64),
                    signal: None,
                    source: "unix_low_byte",
                },
            },
        }
    }

    /// The fields a run's `Exited` event carries next to `code`.
    pub fn event(&self) -> serde_json::Value {
        let mut v = serde_json::json!({"code": self.code, "code_source": self.source});
        if let Some(s) = self.signal {
            v["signal"] = s.into();
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_status_keeps_the_low_byte_and_never_turns_a_failure_into_zero() {
        assert_eq!(unix_code_of(0), 0);
        assert_eq!(unix_code_of(1627), 91);
        assert_eq!(unix_code_of(3010), 194);
        assert_eq!(unix_code_of(1641), 0x69);
        assert_eq!(unix_code_of(0xC000_0005), 5);
        assert_eq!(unix_code_of(0x100), 1);
        assert_eq!(unix_code_of(0xC000_0000), 1);
        assert_eq!(unix_code_of(1), 1);
        assert_eq!(unix_code_of(255), 255);
        assert_eq!(unix_code_of(u32::MAX), 255);
    }

    #[test]
    fn lines_parse_with_and_without_the_pid_and_with_spaces_in_the_image() {
        let l = parse_line("exit c0000005 3 1234 \\??\\C:\\Program Files\\My App\\a b.exe vmmate");
        assert_eq!(
            l,
            Some(Line {
                code: 0xC000_0005,
                pid: None,
                image: "\\??\\C:\\Program Files\\My App\\a b.exe".into()
            })
        );
        assert_eq!(
            parse_line("exit 65b 0 9 \\??\\C:\\x.exe --unknown--").map(|l| l.code),
            Some(1627)
        );
        // the lane patch's lines: the pid after the seconds, an empty name when unknown
        assert_eq!(
            parse_line("exit bc2 1 p4711 7  vmmate"),
            Some(Line {
                code: 3010,
                pid: Some(4711),
                image: String::new()
            })
        );
        assert_eq!(
            parse_line("exit 0 0 p12 7 \\??\\C:\\a b.exe vmmate").map(|l| (l.pid, l.image)),
            Some((Some(12), "\\??\\C:\\a b.exe".to_string()))
        );
        for bad in [
            "",
            "exit",
            "exit zz 0 1 \\??\\C:\\x.exe vmmate",
            "exit 1 x 1 \\??\\C:\\x.exe vmmate",
            "exit 1 0 1",
            "start 1 0 1 \\??\\C:\\x.exe vmmate",
            "exit 100000000 0 1 \\??\\C:\\x.exe vmmate",
            "exit 1 0 px 1 \\??\\C:\\x.exe vmmate",
            "exit 1 0 p1 x \\??\\C:\\x.exe vmmate",
            "exit 1 0 p1",
        ] {
            assert_eq!(parse_line(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn pick_takes_the_programs_last_line_with_a_matching_status() {
        let log = "exit bc2 1 7 \\??\\C:\\windows\\system32\\msiexec.exe vmmate\n\
                   exit 0 0 7 \\??\\C:\\windows\\system32\\conhost.exe vmmate\n\
                   exit 65b 4 7 \\??\\C:\\users\\x\\Temp\\setup.exe vmmate\n\
                   garbage line\n\
                   exit 65b 9 7 \\??\\C:\\Users\\x\\Downloads\\ChromeSetup.exe vmmate\n";
        assert_eq!(pick(log, "msiexec", 194, None), Found::Exact(3010));
        assert_eq!(
            pick(log, "C:\\windows\\system32\\MSIEXEC.EXE", 194, Some(9)),
            Found::Exact(3010)
        );
        assert_eq!(
            pick(
                log,
                "/p/drive_c/users/x/Downloads/chromesetup.exe",
                91,
                None
            ),
            Found::Exact(1627)
        );
        // the status must agree: a line of the same image with another code is not this exit
        assert_eq!(pick(log, "msiexec", 1, None), Found::Nothing);
        assert_eq!(pick(log, "notepad.exe", 91, None), Found::Nothing);
        let twice = "exit 65b 1 7 \\??\\C:\\s.exe a\nexit 1065b 2 7 \\??\\C:\\s.exe a\n";
        assert_eq!(pick(twice, "s.exe", 91, None), Found::Exact(0x1065b));
    }

    #[test]
    fn pick_by_pid_and_never_a_helpers_line() {
        // review exitcode1 F3: a helper's access violation (low byte 5) must not become the code
        // of a program that exited 5
        let log = "exit c0000005 0 p200 7  vmmate\nexit 5 0 p100 7  vmmate\n";
        assert_eq!(pick(log, "setup.exe", 5, Some(100)), Found::Exact(5));
        assert_eq!(
            pick(log, "setup.exe", 5, Some(200)),
            Found::Exact(0xC000_0005)
        );
        // another pid's line is another process, named or not
        let other =
            "exit c0000005 0 p200 7  vmmate\nexit c0000005 0 p200 7 \\??\\C:\\setup.exe vmmate\n";
        assert_eq!(pick(other, "setup.exe", 5, Some(100)), Found::Nothing);
        // the pid unknown: such lines count as nameless or named ones
        assert_eq!(pick(other, "setup.exe", 5, None), Found::Exact(0xC000_0005));
        // the pid's line wins over a named one
        let both = "exit 105 0 p100 7  vmmate\nexit 205 0 p300 7 \\??\\C:\\setup.exe vmmate\n";
        assert_eq!(pick(both, "setup.exe", 5, Some(100)), Found::Exact(0x105));
    }

    #[test]
    fn nameless_lines_only_agree_or_conflict() {
        let nameless = "exit 0 0 7  vmmate\nexit 65b 0 7  vmmate\nexit 0 0 7  vmmate\n\
                        exit 65b 0 7  vmmate\nexit c0000005 0 7  vmmate\n";
        assert_eq!(
            parse_line("exit 0 0 7  vmmate").map(|l| l.image),
            Some(String::new())
        );
        assert_eq!(
            pick(nameless, "setup.exe", 91, Some(1)),
            Found::Agreed(1627)
        );
        assert_eq!(
            pick(nameless, "setup.exe", 5, None),
            Found::Agreed(0xC000_0005)
        );
        assert_eq!(pick(nameless, "setup.exe", 194, None), Found::Nothing);
        let split = "exit 65b 0 7  vmmate\nexit 15b 0 7  vmmate\n";
        assert_eq!(
            pick(split, "setup.exe", 91, None),
            Found::Conflict,
            "ambiguous"
        );
        // a named line of the program wins over nameless ones
        let both = format!("{split}exit 25b 0 7 \\??\\C:\\setup.exe vmmate\n");
        assert_eq!(pick(&both, "setup.exe", 91, None), Found::Exact(0x25b));
    }

    fn status(raw: i32) -> ExitStatus {
        ExitStatus::from_raw(raw)
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ntexit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn append(log: &Path, line: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(log).unwrap();
        writeln!(f, "{line}").unwrap();
    }

    #[test]
    fn resolve_answers_its_own_line_at_once_and_agreed_ones_after_the_window() {
        let home = scratch("win");
        let log = prepare(&home, Path::new("/x/e1")).unwrap();
        let mark = Mark::at(&log);
        append(&log, "exit 65b 0 7  vmmate");
        let t = Instant::now();
        assert_eq!(
            mark.resolve("a.exe", 91, None, Duration::from_millis(150)),
            Some(1627)
        );
        assert!(
            t.elapsed() >= Duration::from_millis(150),
            "waited the window"
        );
        // a conflicting candidate inside the window: the 8-bit status
        append(&log, "exit 15b 0 7  vmmate");
        assert_eq!(mark.resolve("a.exe", 91, None, Duration::ZERO), None);
        let o = Outcome::of(status(91 << 8), Some(&mark), "a.exe", None, Duration::ZERO);
        assert_eq!((o.code, o.source), (Some(91), "unix_low_byte"));
        // its own line (pid) answers without waiting
        append(&log, "exit 25b 0 p42 7  vmmate");
        let t = Instant::now();
        assert_eq!(
            mark.resolve("a.exe", 91, Some(42), Duration::from_secs(5)),
            Some(0x25b)
        );
        assert!(t.elapsed() < Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn outcomes_from_the_log_from_the_status_and_from_signals() {
        let home = scratch("out");
        let log = prepare(&home, Path::new("/h/prefixes/e1")).unwrap();
        assert_eq!(log, home.join("run/exits/e1.log"));
        append(&log, "exit 65b 0 1 \\??\\C:\\old.exe vmmate");
        let mark = Mark::at(&log);
        // a line from before the mark is not this run's
        let o = Outcome::of(
            status(91 << 8),
            Some(&mark),
            "old.exe",
            None,
            Duration::ZERO,
        );
        assert_eq!((o.code, o.source), (Some(91), "unix_low_byte"));
        append(&log, "exit c0000005 0 1 \\??\\C:\\old.exe vmmate");
        append(
            &log,
            "exit bc2 0 1 \\??\\C:\\windows\\system32\\msiexec.exe vmmate",
        );
        let o = Outcome::of(status(5 << 8), Some(&mark), "old.exe", None, Duration::ZERO);
        assert_eq!((o.code, o.source), (Some(0xC000_0005), "nt"));
        let o = Outcome::of(
            status(194 << 8),
            Some(&mark),
            "msiexec",
            None,
            Duration::ZERO,
        );
        assert_eq!(o.code, Some(3010));
        assert_eq!(o.event()["code_source"], "nt");
        // exit 0 is exact without a line
        let o = Outcome::of(status(0), Some(&mark), "none.exe", None, Duration::ZERO);
        assert_eq!((o.code, o.source), (Some(0), "nt"));
        // a signal is not an exit code
        let o = Outcome::of(
            status(libc::SIGKILL),
            Some(&mark),
            "old.exe",
            None,
            Duration::ZERO,
        );
        assert_eq!(
            (o.code, o.signal, o.source),
            (None, Some(libc::SIGKILL), "signal")
        );
        assert_eq!(o.event()["signal"], libc::SIGKILL);
        // no mark (an engine without the log): the 8-bit status
        let o = Outcome::of(status(194 << 8), None, "msiexec", None, Duration::ZERO);
        assert_eq!((o.code, o.source), (Some(194), "unix_low_byte"));
        // truncated by a guest since the mark: read from the start (lines still gated)
        std::fs::write(&log, "exit 65b 0 1 \\??\\C:\\t.exe vmmate\n").unwrap();
        assert_eq!(mark.resolve("t.exe", 91, None, Duration::ZERO), Some(1627));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rotation_swaps_in_a_new_file_and_marks_read_across_it() {
        let home = scratch("rot");
        let log = prepare(&home, Path::new("/p/e2")).unwrap();
        let mark = Mark::at(&log);
        append(&log, "exit 65b 0 1 \\??\\C:\\before.exe vmmate");
        // a log past ROTATE_AT is replaced at the next mark: the old one is `.old`, a writer
        // holding the path (the server opens it per line) finds a file at every moment
        std::fs::OpenOptions::new()
            .write(true)
            .open(&log)
            .unwrap()
            .set_len(ROTATE_AT + 1)
            .unwrap();
        let rotated = Mark::at(&log);
        assert!(old_path(&log).is_file());
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        append(&log, "exit 65b 0 1 \\??\\C:\\new.exe vmmate");
        assert_eq!(
            rotated.resolve("new.exe", 91, None, Duration::ZERO),
            Some(1627)
        );
        assert_eq!(
            rotated.resolve("before.exe", 91, None, Duration::ZERO),
            None
        );
        // the first mark reads the old file's rest (its inode) and the new file
        assert_eq!(
            mark.resolve("new.exe", 91, None, Duration::ZERO),
            Some(1627)
        );
        assert!(!sibling(&log, ".new").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn links_and_foreign_files_are_never_read_and_get_replaced() {
        let home = scratch("lnk");
        let log = prepare(&home, Path::new("/p/e3")).unwrap();
        let mark = Mark::at(&log);
        // a symbolic link in its place is not read
        let other = home.join("other");
        std::fs::write(&other, "exit 65b 0 1 \\??\\C:\\x.exe vmmate\n").unwrap();
        std::fs::remove_file(&log).unwrap();
        std::os::unix::fs::symlink(&other, &log).unwrap();
        assert_eq!(mark.resolve("x.exe", 91, None, Duration::ZERO), None);
        // ... and the next mark (or prepare) moves it away, never following it
        let m2 = Mark::at(&log);
        assert!(std::fs::symlink_metadata(&log).unwrap().is_file());
        assert!(
            std::fs::symlink_metadata(old_path(&log))
                .unwrap()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(&other).unwrap(),
            "exit 65b 0 1 \\??\\C:\\x.exe vmmate\n"
        );
        // a hard link to the log (a guest linking it into its environment): nlink 2, not read
        append(&log, "exit 65b 0 1 \\??\\C:\\x.exe vmmate");
        let hard = home.join("hard");
        std::fs::hard_link(&log, &hard).unwrap();
        assert_eq!(m2.resolve("x.exe", 91, None, Duration::ZERO), None);
        assert!(open_log(&log).is_none());
        assert!(prepare(&home, Path::new("/p/e3")).is_some());
        let (_, m) = open_log(&log).expect("replaced by a fresh file");
        assert_eq!(m.len(), 0);
        // another user's file is not trusted (checked on the metadata: tests cannot chown)
        let (_, m) = open_log(&log).unwrap();
        assert!(sane(&m, uid()));
        assert!(!sane(&m, uid().wrapping_add(1)));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn prepare_refuses_a_shared_or_linked_directory_and_remove_cleans_up() {
        let home = scratch("dir");
        std::fs::create_dir_all(home.join("run")).unwrap();
        // exits as a link to somewhere else: refused
        let elsewhere = home.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, home.join("run/exits")).unwrap();
        assert!(prepare(&home, Path::new("/p/e4")).is_none());
        assert!(std::fs::read_dir(&elsewhere).unwrap().next().is_none());
        std::fs::remove_file(home.join("run/exits")).unwrap();
        // a group/world-writable one: refused
        std::fs::create_dir(home.join("run/exits")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            home.join("run/exits"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert!(prepare(&home, Path::new("/p/e4")).is_none());
        std::fs::set_permissions(
            home.join("run/exits"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let log = prepare(&home, Path::new("/p/e4")).unwrap();
        let m = std::fs::metadata(&log).unwrap();
        assert_eq!(m.mode() & 0o777, 0o600);
        Mark::at(&log);
        std::fs::write(old_path(&log), "").unwrap();
        remove(&home, Path::new("/p/e4"));
        assert!(!log.exists() && !old_path(&log).exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn engine_env_names_the_log() {
        let e = engine_env(Path::new("/h/run/exits/e1.log"));
        assert_eq!(e[0], (LOG_ENV, OsString::from("/h/run/exits/e1.log")));
        assert_eq!(e[1], (APPID_ENV, OsString::from(APPID)));
    }
}
