//! Capability-gap reports. VMMate makes no AI decisions itself: when a run fails, it
//! turns the engine log into structured gaps that the calling agent (Claude Code) can
//! act on, by writing a recipe, installing a dependency, or implementing a missing
//! runtime capability, and then re-running to verify.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GapKind {
    /// A DLL the app imports is not present in the environment.
    MissingDll,
    /// The app called a Windows API the engine does not implement.
    UnimplementedApi,
    /// An exception the engine could not dispatch.
    UnhandledException,
    /// The engine itself failed to start (wineserver, launcher).
    EngineFailure,
    /// The executable could not be loaded at all.
    BadExecutable,
    /// Import check: an imported function is not exported by its DLL (Wine binds a stub).
    MissingImport,
    /// Import check: a delay-loaded DLL is missing (fails at the first call into it).
    MissingDelayDll,
    /// Import check: a DLL of the wrong architecture sits on the search path.
    WrongArchDll,
    /// Import check: an engine DLL that is a plain ARM64 build in an x86-64 process: the engine
    /// maps it (the process starts), but x86-64 code calling into it may crash (a warning).
    Arm64OnlyDll,
    /// Import check: an `api-ms-win-*` / `ext-ms-*` import has no host DLL.
    ApisetUnresolved,
    /// Import check: two of the app's modules import each other (DllMain order).
    ImportCycle,
    /// The controller changed how the program runs to get past an engine limit (a switch it
    /// added, e.g. `--disable-gpu-sandbox` for ARM64 Chromium): not a failure, shown so the
    /// person and the agent know. Its line starts with `vmmate: workaround ` in the engine log
    /// (written by the controller before the engine starts; a program printing the same text
    /// only adds a note).
    Workaround,
}

#[derive(Debug, Clone, Serialize)]
pub struct Gap {
    pub kind: GapKind,
    /// The DLL, function or exception this gap is about.
    pub subject: String,
    /// The log line that proves it.
    pub evidence: String,
    /// What the calling agent can do next.
    pub next_steps: Vec<&'static str>,
}

/// Parse an engine log into gaps, deduplicated by (kind, subject), in first-seen order.
pub fn analyze(log: &str) -> Vec<Gap> {
    let mut gaps: Vec<Gap> = Vec::new();
    let mut push = |kind: GapKind, subject: String, line: &str| {
        if !gaps.iter().any(|g| g.kind == kind && g.subject == subject) {
            let next_steps = steps(&kind);
            gaps.push(Gap {
                kind,
                subject,
                evidence: line.trim().chars().take(400).collect(),
                next_steps,
            });
        }
    };
    for line in log.lines() {
        // the server's object dump names guest objects (events, mutexes, files): never a gap
        if is_object_dump(line) {
            continue;
        }
        if let Some(rest) = after(line, "import_dll Library ") {
            let dll = rest.split_whitespace().next().unwrap_or("").to_string();
            if line.contains("not found") && !dll.is_empty() {
                push(GapKind::MissingDll, dll, line);
                continue;
            }
        }
        if let Some(rest) = after(line, "to unimplemented function ") {
            let f = rest.split([',', ' ']).next().unwrap_or("").to_string();
            push(GapKind::UnimplementedApi, f, line);
            continue;
        }
        if line.contains("unable to dispatch exception")
            || line.contains("Unhandled exception")
            || line.contains("Unhandled page fault")
        {
            let subject = after(line, "code=")
                .or_else(|| after(line, "exception "))
                .map(|s| s.split_whitespace().next().unwrap_or("").to_string())
                .unwrap_or_else(|| "exception".into());
            push(GapKind::UnhandledException, subject, line);
            continue;
        }
        if let Some(w) = line.strip_prefix("vmmate: workaround ") {
            let subject = w.split(" (").next().unwrap_or(w).trim().to_string();
            push(GapKind::Workaround, subject, line);
            continue;
        }
        if line.contains("wine server failed to run")
            || line.contains("Can't check in server_mach_port")
        {
            push(GapKind::EngineFailure, "wineserver".into(), line);
            continue;
        }
        // the server's sync-object failures (a failed map makes creates fail with
        // STATUS_NO_MEMORY); they reach the log when the server shares stderr
        if line.starts_with("msync: error:") {
            push(GapKind::EngineFailure, "wineserver msync".into(), line);
            continue;
        }
        if line.contains("Bad EXE format")
            || line.contains("could not load") && line.contains(".exe")
        {
            push(GapKind::BadExecutable, "executable".into(), line);
        }
    }
    gaps
}

fn after<'a>(line: &'a str, pat: &str) -> Option<&'a str> {
    line.find(pat).map(|i| &line[i + pat.len()..])
}

pub(crate) fn steps(kind: &GapKind) -> Vec<&'static str> {
    match kind {
        GapKind::MissingDll => vec![
            "If the DLL ships with the app or a redistributable, `install` it into the environment (or run the app's installer) and launch again.",
            "If it is a Windows system DLL the engine lacks, this is a runtime capability gap: record the finding and implement it behind the engine boundary.",
        ],
        GapKind::UnimplementedApi => vec![
            "Check whether the app has a code path that avoids this API (settings, command-line flags).",
            "Otherwise implement the function in the runtime, add a regression test that calls it, and re-run this app to verify.",
        ],
        GapKind::UnhandledException => vec![
            "Re-run with tracing to find the faulting module.",
            "Compare against a known-good engine build (A/B) before changing the runtime.",
        ],
        GapKind::EngineFailure => vec![
            "Run `selftest`; a sandbox rule may block the engine. Check the engine log for the denied path.",
        ],
        GapKind::BadExecutable => vec![
            "Confirm the file is a Windows PE for i386/x86_64 and was installed completely (compare sha256).",
        ],
        GapKind::MissingImport => vec![
            "If the DLL ships with the app, install the matching version (the app expects a newer one); if it is a system DLL, the engine lacks this export: implement it behind the engine boundary and re-run.",
            "The app may still run until it calls the function; launch and watch for an unimplemented_api gap naming it.",
        ],
        GapKind::MissingDelayDll => vec![
            "The app starts, but the first call into this DLL fails: install it (redistributable or the app's own files) if the feature matters.",
        ],
        GapKind::WrongArchDll => vec![
            "Install the build of this DLL that matches the app's architecture (x86_64 vs i386) next to the exe; the mismatched copy is ignored.",
        ],
        GapKind::Arm64OnlyDll => vec![
            "A warning, not a failure: the app starts. If it crashes or a feature fails inside this DLL, report it as an engine gap (this DLL needs an ARM64X build so x86-64 code can call it).",
        ],
        GapKind::ApisetUnresolved => vec![
            "This API set is not mapped by the engine's schema: map it to its host DLL in the engine's API-set schema (apisetschema.dll, which the import check reads at run time) or install the DLL that implements it.",
        ],
        GapKind::ImportCycle => vec![
            "Usually harmless; if one of these DLLs crashes in DllMain, the cycle means its dependency was not initialised yet.",
        ],
        GapKind::Workaround => vec![
            "Nothing to do for the app: the controller applied this on purpose. It goes away when the engine limit it works around is fixed.",
        ],
    }
}

/// The last `n` lines of an engine log an agent reads, without known-benign engine
/// banners: MoltenVK's device report (`[mvk-info]` and its tab-indented continuation
/// lines, ~150 lines whenever a process initialises Vulkan) and msync's start-up lines.
/// They carry no signal for the app and used to push its output out of the tail. The
/// full log stays in the run record (`run_log`, `~/.vmmate/runs/<run>/record/`).
pub fn tail(log: &str, n: usize) -> String {
    let lines = without_banners(log);
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn without_banners(log: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = Vec::new();
    let mut in_mvk = false;
    for line in log.lines() {
        if line.starts_with("[mvk-") {
            in_mvk = true;
            continue;
        }
        if in_mvk && line.starts_with('\t') {
            continue;
        }
        in_mvk = false;
        // the server's start banners (its errors stay: `analyze` reports them)
        if line.starts_with("msync: bootstrapped ") || line == "msync: up and running." {
            continue;
        }
        // the server's exit dump: a cold run's tail is the program's last lines, not the dump
        // (the full log keeps it)
        if is_object_dump(line) {
            continue;
        }
        lines.push(line);
    }
    lines
}

/// A line of wineserver's object dump when it is signalled to stop (`0x<addr>:<refs>: <Type>
/// ...`): the server shares a cold run's stderr, so the dump ends that run's log;
/// a warm session's server writes to the session log. Object names in it are the guest's.
fn is_object_dump(line: &str) -> bool {
    line.strip_prefix("0x").is_some_and(|r| {
        let h = r.bytes().take_while(u8::is_ascii_hexdigit).count();
        let rest = &r[h..];
        h >= 8
            && rest.starts_with(':')
            && rest[1..].bytes().take_while(u8::is_ascii_digit).count() > 0
            && rest[1..]
                .trim_start_matches(|c: char| c.is_ascii_digit())
                .starts_with(": ")
    })
}

/// True for a line Wine or its libraries wrote: a debug channel message
/// (`0024:err:module:...`, `0038:0048:fixme:...`) or a loader/server message.
fn is_engine_line(line: &str) -> bool {
    let b = line.as_bytes();
    let hex4 = |i: usize| {
        b.len() >= i + 5 && b[i..i + 4].iter().all(u8::is_ascii_hexdigit) && b[i + 4] == b':'
    };
    let channel = |i: usize| {
        ["err:", "fixme:", "warn:", "trace:", "info:"]
            .iter()
            .any(|c| line.get(i..).is_some_and(|r| r.starts_with(c)))
    };
    is_object_dump(line)
        || (hex4(0) && (channel(5) || (hex4(5) && channel(10))))
        || [
            "wine: ",
            "wine client error",
            "wineserver: ",
            // the server's errors (a program's own "msync: ..." line is dropped from this
            // fallback too, as the banners always were)
            "msync: ",
            "err:",
            "fixme:",
        ]
        .iter()
        .any(|p| line.starts_with(p))
}

/// The last `n` lines a `run` program wrote to stderr. Wine gives a console program its
/// unix stderr as STD_ERROR_HANDLE, which is also where Wine's own messages go, so this
/// is the engine log without Wine's lines and banners (a heuristic over the line format).
pub fn program_stderr(log: &str, n: usize) -> String {
    let lines: Vec<&str> = without_banners(log)
        .into_iter()
        .filter(|l| !is_engine_line(l))
        .collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_missing_dll_unimplemented_api_and_crash() {
        let log = "\
0024:err:module:import_dll Library MSVCP140.dll (which is needed by L\"C:\\\\app\\\\app.exe\") not found
0024:err:module:import_dll Library MSVCP140.dll (which is needed by L\"C:\\\\app\\\\x.dll\") not found
wine: Call from 7BC6F0A2 to unimplemented function api-ms-win-core-foo.dll.FooBar, aborting
00f4:err:seh:NtRaiseException Exception frame is not in stack limits => unable to dispatch exception.
";
        let g = analyze(log);
        assert_eq!(g.len(), 3, "{g:#?}");
        assert_eq!(g[0].kind, GapKind::MissingDll);
        assert_eq!(g[0].subject, "MSVCP140.dll");
        assert_eq!(g[1].kind, GapKind::UnimplementedApi);
        assert_eq!(g[1].subject, "api-ms-win-core-foo.dll.FooBar");
        assert_eq!(g[2].kind, GapKind::UnhandledException);
        assert!(g.iter().all(|x| !x.next_steps.is_empty()));
    }

    #[test]
    fn controller_workarounds_are_reported() {
        let line = crate::runtime::CHROMIUM_GPU_SANDBOX_NOTE;
        let g = analyze(&format!("{line}\n0024:fixme:x:y\n{line}\n"));
        assert_eq!(g.len(), 1, "{g:#?}");
        assert_eq!(g[0].kind, GapKind::Workaround);
        assert_eq!(g[0].subject, "gpu-sandbox disabled: ARM64 Chromium");
        let g = analyze(crate::edgeac::NOTE);
        assert_eq!(g.len(), 1, "{g:#?}");
        assert_eq!(g[0].kind, GapKind::Workaround);
        assert_eq!(
            g[0].subject,
            "renderer-appcontainer disabled: Microsoft Edge"
        );
        // only at the start of a line (the controller writes it so)
        assert!(analyze("x vmmate: workaround a (b)").is_empty());
    }

    #[test]
    fn server_object_dump_is_not_program_stderr() {
        let log = "0x789d03a800:1: Fd unix_fd=94 user=0x0 options=00000020 inode=0x789d438d20 disp_flags=0
0x789d438d20:1: Inode device=0x101d32270 ino=151864eb
0x75d888c000:1: [\\KnownDlls32\\win32u.dll] Mapping size=0000000000041000
my own: 0x12:3: not a dump
0xzz:1: neither
";
        assert_eq!(
            program_stderr(log, 40),
            "my own: 0x12:3: not a dump\n0xzz:1: neither"
        );
    }

    #[test]
    fn service_host_gaps_are_reported() {
        // vmmate-svchost (services "rust") reports calls outside its subset this way.
        let g = analyze(
            "0030:0048:fixme:mvsvchost:gap call to unimplemented function svcctl.NotifyServiceStatusChange\n",
        );
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].kind, GapKind::UnimplementedApi);
        assert_eq!(g[0].subject, "svcctl.NotifyServiceStatusChange");
    }

    #[test]
    fn server_msync_errors_are_gaps_and_stay_in_the_tail() {
        let log = "msync: bootstrapped mach port on wine-1-msync.\nmsync: up and running.\n\
msync: error: mapping shm page 3 (of 262144) failed with 3: (os/kern) no space available\n\
msync: error: mapping shm page 3 (of 262144) failed with 3: (os/kern) no space available\n\
to-stderr\n";
        let g = analyze(log);
        assert_eq!(g.len(), 1, "{g:#?}");
        assert_eq!(g[0].kind, GapKind::EngineFailure);
        assert_eq!(g[0].subject, "wineserver msync");
        assert!(g[0].evidence.contains("mapping shm page 3"));
        let t = tail(log, 3);
        assert!(t.starts_with("msync: error: mapping"), "{t}");
        assert!(!tail(log, 10).contains("up and running"));
        // never taken for the program's stderr (an engine without the split)
        assert_eq!(program_stderr(log, 10), "to-stderr");
    }

    #[test]
    fn the_servers_exit_dump_is_neither_tail_nor_gap() {
        // a cold run's log ends with the dump; guest object names in it are not gaps
        let log = "0024:err:module:x first\nlast program line\n\
0x75050325e0:1: Inproc sync type=1, msync idx=436\n\
0x7504c50100:1: [\\\\BaseNamedObjects\\\\Unhandled exception code=c0000005] Event\n\
0x7504866200:1: [\\\\KnownDlls\\\\could not load x.exe] Mapping size=1\n\
0x10343e370:66: Device dev=100000d\n";
        assert_eq!(tail(log, 2), "0024:err:module:x first\nlast program line");
        assert!(analyze(log).is_empty(), "{:#?}", analyze(log));
    }

    #[test]
    fn engine_failure_from_sandbox_denial_is_reported() {
        let g = analyze(
            "wineserver: Can't check in server_mach_port\nwine: for some mysterious reason, the wine server failed to run.",
        );
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].kind, GapKind::EngineFailure);
    }

    #[test]
    fn clean_log_has_no_gaps_and_tail_is_bounded() {
        assert!(analyze("Using a 32-bit prefix in Wow64 mode\n").is_empty());
        assert_eq!(tail("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(tail("a", 5), "a");
    }

    #[test]
    fn program_stderr_is_the_log_without_wine_lines() {
        let log = "msync: up and running.\n\
002c:err:winediag:getaddrinfo Failed to resolve your host name IP\n\
0038:0048:fixme:mvsvchost:gap call to unimplemented function x\n\
wine: Unhandled page fault\n\
to-stderr \n\
[mvk-info] GPU device:\n\tmodel: Apple M2\n\
error: file not found: abc\n\
fixme:ole:thing\n";
        assert_eq!(
            program_stderr(log, 10),
            "to-stderr \nerror: file not found: abc"
        );
        assert_eq!(program_stderr(log, 1), "error: file not found: abc");
        assert_eq!(program_stderr("", 5), "");
    }

    #[test]
    fn tail_drops_moltenvk_and_msync_banners() {
        let log = "msync: bootstrapped mach port on wine-1-msync.\nmsync: up and running.\n\
hi\n[mvk-info] MoltenVK version 1.4.1\n\tVK_KHR_surface v25\n\tVK_MVK_moltenvk v37\n\
[mvk-info] GPU device:\n\tmodel: Apple M2\nVolume in drive C has no label.\n\tindented app line\n";
        assert_eq!(
            tail(log, 10),
            "hi\nVolume in drive C has no label.\n\tindented app line"
        );
        assert_eq!(tail(log, 1), "\tindented app line");
    }
}
