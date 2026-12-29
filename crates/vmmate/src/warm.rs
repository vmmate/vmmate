//! Warm sessions (docs/designs/controller-warm-session.md, rev 3 to 3.2): an environment's
//! wineserver and services kept between agent `run`s, so a short command does not pay a server
//! start and wineboot each time. `VMMATE_WARM_SESSION_S`: the idle window in seconds, default
//! 60; `0` turns warm sessions off.
//!
//! This module holds the pieces that need no `Runtime`: the registry change counter reader
//! (vmmate-server's mirror header, read as a file format; the controller does not link the
//! LGPL crate), the session marker, the leftover rule's system images, eligibility rules and
//! the continuous clock. `runtime.rs` holds the session lifecycle.

use std::fs::File;
use std::io::Write as _;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The controller variable that turns warm sessions on: the idle window in seconds.
pub const ENV_WINDOW: &str = "VMMATE_WARM_SESSION_S";
/// Longest idle window accepted (seconds).
pub const WINDOW_MAX_S: u64 = 600;
/// The server's own persistence delay is the window plus this margin (rev 3, "expiry").
pub const SERVER_MARGIN_S: u64 = 10;
/// A session older than this is ended at its next use (the Mac's fonts are seeded at its start).
pub const MAX_AGE_S: u64 = 600;
/// Warm environments per controller.
pub const CAP: usize = 2;
/// How long processes still exiting after a run get before they count as leftovers.
pub const SETTLE_MS: u64 = 300;

/// The idle window when `VMMATE_WARM_SESSION_S` is unset (or not a number).
pub const WINDOW_DEFAULT_S: u64 = 60;

/// The idle window from the controller's environment: `VMMATE_WARM_SESSION_S`, default
/// `WINDOW_DEFAULT_S`; `0` turns warm sessions off.
pub fn window_s() -> u64 {
    parse_window(std::env::var(ENV_WINDOW).ok().as_deref())
}

/// The controller variable that keeps the second-run rule: `0` makes an environment's first
/// run in a burst cold (the session starts at the second); anything else, or unset, starts the
/// session at the first eligible run (launch-perf lane, 2026-10-21: a cold run and then a
/// session start paid two boots for the first two runs of every environment).
pub const ENV_FIRST: &str = "VMMATE_WARM_FIRST";

/// The controller variable that turns off the pre-boot of a fresh environment's session
/// (`VMMATE_PREBOOT=0`); on by default.
pub const ENV_PREBOOT: &str = "VMMATE_PREBOOT";

/// Whether `env_create` / `env_reset` start the environment's session in the background (a
/// pre-boot is a first run: `VMMATE_WARM_FIRST=0` turns it off too).
pub fn preboot_on() -> bool {
    parse_first(std::env::var(ENV_PREBOOT).ok().as_deref())
}

/// Whether an eligible run with no recent run on its environment starts a session.
pub fn first_run_starts() -> bool {
    parse_first(std::env::var(ENV_FIRST).ok().as_deref())
}

/// The controller variable that turns off a `launch` joining its environment's pre-booted
/// session (`VMMATE_LAUNCH_ADOPT=0`: every launch boots its own, as before); on by default.
pub const ENV_ADOPT: &str = "VMMATE_LAUNCH_ADOPT";

/// The controller variable that keeps runs carrying the d2d1 device route (`VMMATE_D2D=ours|fx`,
/// runtime.rs `routes_d2d`) cold (`VMMATE_WARM_D2D=0`: the rule before flip-blockers); on by
/// default. The route is part of the run's environment, so it is in the session key: a routed run
/// joins only a session started (or pre-booted) with the same route, never an unrouted one. It
/// opens the GPU only when d2d1 creates its device, inside the run's own process, which exits at
/// the run's end like any other: the session keeps no GPU state.
pub const ENV_WARM_D2D: &str = "VMMATE_WARM_D2D";

/// Whether a run carrying the d2d1 device route may be warm.
pub fn d2d_route_warm() -> bool {
    parse_first(std::env::var(ENV_WARM_D2D).ok().as_deref())
}

/// Whether a `launch` may adopt its environment's pre-booted session (launch-adopt lane,
/// controller-warm-session.md increment 4).
pub fn adopt_on() -> bool {
    parse_first(std::env::var(ENV_ADOPT).ok().as_deref())
}

/// Variables of a launch's command that only its own program (and what that program starts)
/// reads, never a session process: the app's pipeline-manifest directory and the boot
/// step's desktop request (read by the boot step only, and stripped from the desktop
/// process it starts), whether a crash of the app shows winedbg's dialog (crash.rs: a
/// person's launch does, an agent's does not; winedbg reads it in the crashing process), and
/// the x64 host machine an Inno Setup installer that admits only x64 hosts is shown
/// (`VMMATE_HOST_MACHINE`, `inno::HOST_ENV`: engine patch 0189 reads it from the calling
/// process's own environment in kernelbase `IsWow64Process2`, so no session process is
/// affected; without it here such a launch never adopted a pre-boot), and the upscaler front ends
/// and NVIDIA identity of a game launch (`VMMATE_UPSCALE_FRONTENDS`, `VMMATE_UPSCALE_NGX`,
/// docs/designs/perfmode.md PM4: decided per program from its own files, read only by
/// vmmate_d3d and vmmate-upscale in the processes that load our Direct3D, which no session
/// process does), and whether a program is told that desktop composition is off (`VMMATE_DWM`,
/// runtime.rs `apply_dwm`: read by dwmapi in the program that asks; no session process does), and
/// whether its window placement is relative to the work area (`VMMATE_PLACEMENT`, runtime.rs
/// `apply_placement`: read by win32u in the program that asks).
/// They are the only variables the launch key leaves out (besides the
/// d3d8/ddraw layer overrides, `strip_layer_overrides`): a pre-boot cannot
/// know the app's manifest, and the app gets its own value of each through its own command,
/// as on the cold path. Everything else (display, frames, Direct3D overrides and logs, frame
/// metrics and the HUD, trace, locale, the spawner's environment: GPU identity, egress, host
/// name, devices, x86 knobs) must be equal.
pub fn app_only_var(name: &str) -> bool {
    let rest = name.strip_prefix("VMMATE_");
    matches!(
        rest,
        Some(
            "PIPELINES"
                | "BOOT_DESKTOP"
                | "CRASH_DIALOG"
                | "HOST_MACHINE"
                | "UPSCALE_FRONTENDS"
                | "UPSCALE_NGX"
                | "DWM"
                | "PLACEMENT"
        )
    )
}

/// The launch session key (launch-adopt): what a pre-booted session must share with a
/// `launch` that joins it. The host's sandbox profile (grants, devices, capture, egress,
/// serial nodes), the launch command's full environment as the host would start it minus the
/// app-only variables (`app_only_var`), and the environment's services profile and egress mode
/// (fixed at env_create; named so that the key states it). Domain-separated from the run key.
pub fn launch_key(
    profile: &str,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    services: &str,
    egress: Option<&str>,
) -> String {
    let mut kept: Vec<(std::ffi::OsString, std::ffi::OsString)> = env
        .iter()
        .filter(|(k, _)| !k.to_str().is_some_and(app_only_var))
        .cloned()
        .collect();
    strip_layer_overrides(&mut kept);
    let inner = session_key(profile, &kept);
    let mut s = Vec::new();
    for part in [
        "vmmate-launch-key-1",
        services,
        egress.unwrap_or("-"),
        inner.as_str(),
    ] {
        s.extend_from_slice(&(part.len() as u64).to_le_bytes());
        s.extend_from_slice(part.as_bytes());
    }
    crate::util::sha256_hex(&s)
}

/// The DLL overrides of vmmate's Direct3D layers over its Direct3D 9 (`d3d8=n,b`, `ddraw=n,b`:
/// runtime.rs `D3d9::apply_layer`) and what comes with them (vmmate-d3d's log file and the
/// layers' knobs), taken out of a launch key's environment. A pre-boot keys its
/// adopter by the command of a default launch (`Runtime::unnamed_launch_options`, e2e-fix,
/// 2026-11-03), so a default launch with vmmate's d3d9/d3d11/d3d12 (and d3d8/ddraw) adopts a
/// session whose own processes run with Wine's overrides; that is safe because no session
/// process (wineserver, services, explorer, plugplay, winedevice, rpcss) loads a Direct3D DLL,
/// and the adopted app gets its overrides through its own command, as on the cold path. This
/// strip is kept on top for launches whose d3d8/ddraw differ from the default only (a named
/// `d3d8`/`ddraw`, `VMMATE_D3D8_DDRAW_DEFAULT=wine` set after the pre-boot): they still adopt.
/// Every other override (d3d9, d3d11, d3d12) stays in the key: a launch that names another one
/// runs cold. The run key (`session_key`) is unchanged.
fn strip_layer_overrides(env: &mut Vec<(std::ffi::OsString, std::ffi::OsString)>) {
    const LAYERS: [&str; 2] = ["d3d8=n,b", "ddraw=n,b"];
    const WITH: [&str; 5] = [
        "D3D_LOG",
        "D3D8_VSYNC",
        "D3D8_DEBUG",
        "D3D8_DEBUG_MARK",
        "DDRAW_DEBUG",
    ];
    let mut stripped = false;
    env.retain_mut(|(k, v)| {
        if k != "WINEDLLOVERRIDES" {
            return true;
        }
        let Some(cur) = v.to_str() else { return true };
        let rest: Vec<&str> = cur
            .split(';')
            .filter(|e| !LAYERS.contains(&e.trim()))
            .collect();
        if rest.len() == cur.split(';').count() {
            return true;
        }
        stripped = true;
        let rest = rest.join(";");
        if rest.is_empty() {
            return false;
        }
        *v = rest.into();
        true
    });
    if stripped {
        env.retain(|(k, _)| {
            let rest = k.to_str().and_then(|n| n.strip_prefix("VMMATE_"));
            !rest.is_some_and(|r| WITH.contains(&r))
        });
    }
}

fn parse_first(v: Option<&str>) -> bool {
    v.map(str::trim) != Some("0")
}

/// Unset: the default. Set: a number of seconds; anything else (`off`, `no`, empty, junk) is 0,
/// so the variable is always a safe off switch.
fn parse_window(v: Option<&str>) -> u64 {
    match v {
        None => WINDOW_DEFAULT_S,
        Some(v) => v.trim().parse::<u64>().unwrap_or(0).min(WINDOW_MAX_S),
    }
}

/// Nanoseconds of the continuous clock: `CLOCK_MONOTONIC` on Darwin counts through sleep, as
/// Wine's server timeouts (`mach_continuous_time`) do; `Instant` does not.
pub fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes into the local timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

// ---- the change counter (crates/vmmate-server/src/layout.rs W_CHG_*; ABI pinned by
// crates/vmmate-server/testdata/mirror-header-chg.bin, read by the test below) ----

const HEADER_SIZE: usize = 4096;
const H_MAGIC: usize = 0;
const MIRROR_MAGIC: u64 = u64::from_le_bytes(*b"VMMREGM1");
const W_CHG_MAGIC: usize = 3584;
const W_CHG_GEN: usize = 3592;
const W_CHG_WATCH_GEN: usize = 3600;
const W_CHG_WATCH_MASK: usize = 3608;
const CHG_MAGIC: u64 = u64::from_le_bytes(*b"VMMCHG01");
/// Watched-class bit: a registry link on a watched path (no session is kept then).
pub const CHG_LINKED: u64 = 8;
/// The mirror file in the server directory.
pub const MIRROR_FILE: &str = "vmmate-registry";

/// The registry change counter of a running native server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    /// Every registry change since the server's hives were loaded.
    pub changes: u64,
    /// Changes in a watched class (RUN, PFRO, SERVICES).
    pub watch_gen: u64,
    /// The watched classes changed (sticky), plus `CHG_LINKED`.
    pub watch_mask: u64,
}

/// The counters in a mirror header, or None (not a mirror, or a server without the counter).
pub fn parse_header(h: &[u8]) -> Option<Counters> {
    let at =
        |o: usize| -> Option<u64> { Some(u64::from_le_bytes(h.get(o..o + 8)?.try_into().ok()?)) };
    if h.len() < HEADER_SIZE || at(H_MAGIC)? != MIRROR_MAGIC || at(W_CHG_MAGIC)? != CHG_MAGIC {
        return None;
    }
    Some(Counters {
        changes: at(W_CHG_GEN)?,
        watch_gen: at(W_CHG_WATCH_GEN)?,
        watch_mask: at(W_CHG_WATCH_MASK)?,
    })
}

/// Read the counters of the server whose directory is `server_dir`. The directory is writable
/// from the sandbox, so nothing is trusted: the file is opened without following a link and
/// without blocking (a FIFO planted there), must be a regular file of this user of at least
/// 4 KiB, and the header is read twice and accepted only when both reads agree. None means
/// "unknown", which the caller treats as "changed".
pub fn read_counters(server_dir: &Path) -> Option<Counters> {
    let dir = std::ffi::CString::new(server_dir.as_os_str().as_encoded_bytes()).ok()?;
    let name = std::ffi::CString::new(MIRROR_FILE).ok()?;
    // SAFETY: plain open/openat of NUL-terminated paths; the descriptors are owned below.
    let dfd = unsafe {
        libc::open(
            dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dfd < 0 {
        return None;
    }
    // SAFETY: dfd is a fresh descriptor we own.
    let dir_f = unsafe { File::from_raw_fd(dfd) };
    // SAFETY: as above.
    let fd = unsafe {
        libc::openat(
            dir_f.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd is a fresh descriptor we own.
    let f = unsafe { File::from_raw_fd(fd) };
    let m = f.metadata().ok()?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !m.file_type().is_file() || m.uid() != uid || m.len() < HEADER_SIZE as u64 {
        return None;
    }
    let read = || -> Option<Vec<u8>> {
        use std::os::unix::fs::FileExt;
        let mut b = vec![0u8; HEADER_SIZE];
        f.read_exact_at(&mut b, 0).ok()?;
        Some(b)
    };
    let a = parse_header(&read()?)?;
    let b = parse_header(&read()?)?;
    (a == b).then_some(a)
}

// ---- the session marker (<home>/envs/<id>.warm) ----

/// Written at a session's start, removed at its end: lets a later controller find a session
/// whose controller died, and lets another controller refuse reads that would join it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Marker {
    pub session: String,
    pub controller_pid: i32,
    pub controller_start: Option<(u64, u64)>,
    pub server_pid: Option<i32>,
    pub server_start: Option<(u64, u64)>,
}

impl Marker {
    /// Whether the controller that wrote it is alive (pid and start time: pids are reused).
    pub fn controller_alive(&self) -> bool {
        self.controller_pid > 0
            && crate::run::pid_exists(self.controller_pid)
            && crate::run::process_start(self.controller_pid) == self.controller_start
    }
}

pub fn marker_path(envs_root: &Path, id: &str) -> PathBuf {
    envs_root.join(format!("{id}.warm"))
}

pub fn write_marker(path: &Path, m: &Marker) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("warm.{}", std::process::id()));
    let mut f = File::create(&tmp)?;
    f.write_all(&serde_json::to_vec(m).map_err(std::io::Error::other)?)?;
    drop(f);
    std::fs::rename(&tmp, path)
}

pub fn read_marker(path: &Path) -> Option<Marker> {
    let b = std::fs::read(path).ok()?;
    if b.len() > 4096 {
        return None;
    }
    serde_json::from_slice(&b).ok()
}

// ---- eligibility and the leftover rule ----

/// Wine's background programs that may live in a session between runs. Matched by the full
/// system path of argv[0] (Wine builds argv from the guest's command line, so a base name alone
/// could be any program); an empty argv[0] is not one. conhost and wineboot are not here: they
/// end with the run or the boot.
const SYSTEM_IMAGES: &[&str] = &[
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "svchost.exe",
    "explorer.exe",
    "rpcss.exe",
];

pub fn is_system_image(argv0: &str) -> bool {
    let a = argv0.to_ascii_lowercase();
    ["c:\\windows\\system32\\", "c:\\windows\\syswow64\\"]
        .iter()
        .any(|d| {
            a.strip_prefix(d)
                .is_some_and(|rest| SYSTEM_IMAGES.contains(&rest))
        })
}

/// An unclaimed pre-started loader (engine patch 0045, vmmate-ntmem `spare.rs`): a process
/// started ahead of demand that has not become a program yet. Wine's system processes keep one
/// each, so it belongs to the session. Recognized positively by the exec-time layout a spare is
/// started with and a claim overwrites: argc `SPARE_ARGC` (256), argv[1] exactly `SPARE_PAD`
/// spaces, and `VMMATE_SPARE=<fd>:mvsp1` in the environment. A claimed spare's arguments are
/// placed over that area (the program's command line), so it no longer matches. (When a claim's
/// arguments do not fit, the engine leaves the spare's own argv: such a program still looks
/// unclaimed; an engine change that blanks the area then is open.) Like argv[0], this is
/// guest-forgeable: a correctness signal, not a boundary.
pub fn is_spare_loader(pid: i32) -> bool {
    procargs(pid).is_some_and(|b| is_spare_block(&b))
}

/// vmmate-ntmem `spare::ARGC` and `spare::ARG_SPACE` (the controller does not link the crate).
const SPARE_ARGC: usize = 256;
const SPARE_PAD: usize = 32 * 1024;

/// `is_spare_loader` on a KERN_PROCARGS2 block: argc (i32), exec path, NUL padding, argv,
/// environment. (Apple's platform binaries show no environment there; the engine's loader does.)
fn is_spare_block(buf: &[u8]) -> bool {
    let Some(argc) = buf
        .get(..4)
        .and_then(|b| b.try_into().ok())
        .map(i32::from_ne_bytes)
    else {
        return false;
    };
    if argc != SPARE_ARGC as i32 {
        return false;
    }
    let rest = &buf[4..];
    let Some(path_end) = rest.iter().position(|&b| b == 0) else {
        return false;
    };
    let Some(skip) = rest[path_end..].iter().position(|&b| b != 0) else {
        return false;
    };
    let mut strs = rest[path_end + skip..].split(|&b| b == 0);
    let _argv0 = strs.next();
    let pad_ok = strs
        .next()
        .is_some_and(|a| a.len() == SPARE_PAD && a.iter().all(|&c| c == b' '));
    // the remaining argv entries (empty), then the environment
    let var_ok = strs
        .skip(SPARE_ARGC - 2)
        .any(|e| e.starts_with(b"VMMATE_SPARE=") && e.ends_with(b":mvsp1"));
    pad_ok && var_ok
}

/// The raw KERN_PROCARGS2 block of a process of this user (`run::procargs_block`).
fn procargs(pid: i32) -> Option<Vec<u8>> {
    crate::run::procargs_block(pid)
}

/// A program the warm path never runs (an installer leaves work for the next boot).
pub fn is_installer(exe_dos: &str) -> bool {
    let base = exe_dos
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    base.ends_with(".msi")
        || ["setup", "install", "unins", "msiexec"]
            .iter()
            .any(|w| base.contains(w))
}

/// `kern.memorystatus_vm_pressure_level` at warning (2) or above.
pub fn memory_pressure_high() -> bool {
    let mut level: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    let name = c"kern.memorystatus_vm_pressure_level";
    // SAFETY: sysctlbyname reads an int into the local; len is its size.
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut level as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    r == 0 && level >= 2
}

/// Identity of the files wineboot acts on at a session's boot (rev 3.1 item 10): wininit.ini
/// renames and the prefix update stamp. A change between boot and a run's end ends the session.
pub fn boot_files(prefix: &Path) -> Vec<Option<(u64, u64, i64, i64)>> {
    ["drive_c/windows/wininit.ini", ".update-timestamp"]
        .iter()
        .map(|p| {
            let p = prefix.join(p);
            // no look through a `windows` a run linked out of the prefix (it reads as absent, a
            // change, so the session ends)
            crate::env::no_symlinks_in_parents(prefix, &p).ok()?;
            std::fs::symlink_metadata(&p)
                .ok()
                .map(|m| (m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
        })
        .collect()
}

/// The session key (rev 3.1 item 14): the host's sandbox profile and the program's full
/// environment. Nothing per run is in either (warm runs have no guest directory).
pub fn session_key(profile: &str, env: &[(std::ffi::OsString, std::ffi::OsString)]) -> String {
    let mut s = Vec::with_capacity(profile.len() + 1024);
    s.extend_from_slice(profile.as_bytes());
    let mut kv: Vec<_> = env.iter().collect();
    kv.sort();
    for (k, v) in kv {
        for b in [k.as_encoded_bytes(), v.as_encoded_bytes()] {
            s.extend_from_slice(&(b.len() as u64).to_le_bytes());
            s.extend_from_slice(b);
        }
    }
    crate::util::sha256_hex(&s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golden() -> Vec<u8> {
        std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../vmmate-server/testdata/mirror-header-chg.bin"
        ))
        .unwrap()
    }

    #[test]
    fn parses_the_servers_golden_header() {
        // vmmate-server's test writes this header (5 changes, 3 watched: RUN twice, SERVICES
        // once; CHG_LINKED set at enable); a layout change on either side fails one test
        let c = parse_header(&golden()).unwrap();
        assert_eq!(
            c,
            Counters {
                changes: 5,
                watch_gen: 3,
                watch_mask: 1 | 4 | CHG_LINKED
            }
        );
        // without the counter's magic (an older server, the in-wineserver writer): unknown
        let mut h = golden();
        h[W_CHG_MAGIC] ^= 1;
        assert_eq!(parse_header(&h), None);
        let mut h = golden();
        h[0] ^= 1;
        assert_eq!(parse_header(&h), None);
        assert_eq!(parse_header(&golden()[..100]), None);
    }

    #[test]
    fn boot_files_look_through_no_link() {
        let d = std::env::temp_dir().join(format!("vmm-bootfiles-{}", crate::env::new_id()));
        let out = d.join("out");
        let p = d.join("env");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::create_dir_all(p.join("drive_c/windows")).unwrap();
        std::fs::write(p.join("drive_c/windows/wininit.ini"), b"x").unwrap();
        assert!(boot_files(&p)[0].is_some());
        std::fs::remove_dir_all(p.join("drive_c/windows")).unwrap();
        std::fs::write(out.join("wininit.ini"), b"x").unwrap();
        std::os::unix::fs::symlink(&out, p.join("drive_c/windows")).unwrap();
        assert_eq!(boot_files(&p)[0], None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reader_refuses_links_fifos_short_files() {
        let d = std::env::temp_dir().join(format!("vmm-warm-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        // missing
        assert_eq!(read_counters(&d), None);
        // a real header
        std::fs::write(d.join(MIRROR_FILE), golden()).unwrap();
        assert_eq!(read_counters(&d).unwrap().changes, 5);
        // a link to a header is not followed
        let other = d.join("elsewhere");
        std::fs::rename(d.join(MIRROR_FILE), &other).unwrap();
        std::os::unix::fs::symlink(&other, d.join(MIRROR_FILE)).unwrap();
        assert_eq!(read_counters(&d), None);
        std::fs::remove_file(d.join(MIRROR_FILE)).unwrap();
        // a FIFO does not block
        let p = std::ffi::CString::new(d.join(MIRROR_FILE).as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: mkfifo of a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(p.as_ptr(), 0o600) }, 0);
        assert_eq!(read_counters(&d), None);
        std::fs::remove_file(d.join(MIRROR_FILE)).unwrap();
        // short
        std::fs::write(d.join(MIRROR_FILE), &golden()[..2048]).unwrap();
        assert_eq!(read_counters(&d), None);
        // the directory itself a link: refused
        let l = d.with_extension("lnk");
        std::os::unix::fs::symlink(&d, &l).unwrap();
        std::fs::write(d.join(MIRROR_FILE), golden()).unwrap();
        assert_eq!(read_counters(&l), None);
        let _ = std::fs::remove_file(&l);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn system_images_by_full_path_only() {
        assert!(is_system_image("C:\\windows\\system32\\services.exe"));
        assert!(is_system_image("C:\\WINDOWS\\SysWOW64\\svchost.exe"));
        assert!(!is_system_image("C:\\temp\\svchost.exe"));
        assert!(!is_system_image("svchost.exe"));
        assert!(!is_system_image(""));
        assert!(!is_system_image("C:\\windows\\system32\\conhost.exe"));
        assert!(!is_system_image("C:\\windows\\system32\\wineboot.exe"));
        assert!(!is_system_image("C:\\windows\\system32\\sub\\services.exe"));
    }

    #[test]
    fn spare_loaders_are_recognized_by_their_exec_layout() {
        let pad = " ".repeat(SPARE_PAD);
        let block = |argc: usize, argv: &[&str], env: &[&str]| {
            let mut b = (argc as i32).to_ne_bytes().to_vec();
            b.extend_from_slice(b"/engine/wine\0\0\0");
            for a in argv.iter().chain(env) {
                b.extend_from_slice(a.as_bytes());
                b.push(0);
            }
            b
        };
        let spare_argv = |pad: &str| {
            let mut v = vec!["/engine/wine".to_string(), pad.to_string()];
            v.extend(std::iter::repeat_n(String::new(), SPARE_ARGC - 2));
            v
        };
        let env = ["CYGWIN=disable_pcon", "VMMATE_SPARE=7:mvsp1", "HOME=/u"];
        let a = spare_argv(&pad);
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        // unclaimed
        assert!(is_spare_block(&block(SPARE_ARGC, &a, &env)));
        // claimed: the program's command line placed over the area, absolute or relative
        let mut claimed = vec!["ping", "-n", "1"];
        claimed.extend(std::iter::repeat_n("", SPARE_ARGC - 3));
        assert!(!is_spare_block(&block(SPARE_ARGC, &claimed, &env)));
        let mut claimed = vec!["C:\\windows\\system32\\rpcss.exe", ""];
        claimed.extend(std::iter::repeat_n("", SPARE_ARGC - 2));
        assert!(!is_spare_block(&block(SPARE_ARGC, &claimed, &env)));
        // another argc, a pad of another length, no or another variable
        assert!(!is_spare_block(&block(3, &a[..3], &env)));
        let short = spare_argv(&pad[1..]);
        let short: Vec<&str> = short.iter().map(String::as_str).collect();
        assert!(!is_spare_block(&block(SPARE_ARGC, &short, &env)));
        assert!(!is_spare_block(&block(SPARE_ARGC, &a, &["HOME=/u"])));
        assert!(!is_spare_block(&block(
            SPARE_ARGC,
            &a,
            &["VMMATE_SPARE=7:x"]
        )));
        assert!(!is_spare_block(&[1, 0]));
    }

    #[test]
    fn window_default_off_switch_and_cap() {
        assert_eq!(parse_window(None), 60);
        assert_eq!(parse_window(Some("0")), 0, "the off switch");
        assert_eq!(parse_window(Some(" 15 ")), 15);
        assert_eq!(
            parse_window(Some("junk")),
            0,
            "anything but a number is off"
        );
        assert_eq!(parse_window(Some("off")), 0);
        assert_eq!(parse_window(Some("")), 0);
        assert_eq!(parse_window(Some("-1")), 0);
        assert_eq!(parse_window(Some("100000")), WINDOW_MAX_S);
    }

    #[test]
    fn first_run_rule_switch() {
        assert!(
            parse_first(None),
            "the first run starts a session by default"
        );
        assert!(!parse_first(Some("0")), "0 keeps the second-run rule");
        assert!(!parse_first(Some(" 0 ")));
        assert!(parse_first(Some("1")));
    }

    #[test]
    fn installers_and_keys() {
        assert!(is_installer("C:\\dl\\Setup.exe"));
        assert!(is_installer("C:\\dl\\foo.MSI"));
        assert!(is_installer("C:\\windows\\system32\\msiexec.exe"));
        assert!(is_installer("C:\\app\\unins000.exe"));
        assert!(!is_installer("C:\\windows\\system32\\cmd.exe"));
        let e = |v: &[(&str, &str)]| -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
            v.iter().map(|(a, b)| (a.into(), b.into())).collect()
        };
        let k1 = session_key("p", &e(&[("A", "1"), ("B", "2")]));
        assert_eq!(
            k1,
            session_key("p", &e(&[("B", "2"), ("A", "1")])),
            "order-free"
        );
        assert_ne!(k1, session_key("p", &e(&[("A", "1"), ("B", "3")])));
        assert_ne!(k1, session_key("q", &e(&[("A", "1"), ("B", "2")])));
        assert_ne!(
            session_key("p", &e(&[("A", "1=B")])),
            session_key("p", &e(&[("A=1", "B")])),
            "keys and values cannot run together"
        );
    }

    #[test]
    fn adopt_switch_and_the_launch_key() {
        assert!(parse_first(None), "adoption is on by default (same parser)");
        let e = |v: &[(&str, &str)]| -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
            v.iter().map(|(a, b)| (a.into(), b.into())).collect()
        };
        for v in [
            "VMMATE_PIPELINES",
            "VMMATE_BOOT_DESKTOP",
            "VMMATE_CRASH_DIALOG",
            "VMMATE_HOST_MACHINE",
            "VMMATE_UPSCALE_FRONTENDS",
            "VMMATE_UPSCALE_NGX",
            "VMMATE_DWM",
            "VMMATE_PLACEMENT",
        ] {
            assert!(app_only_var(v), "{v}");
        }
        for v in [
            "VMMATE_DISPLAY",
            "VMMATE_FRAMES",
            "VMMATE_HUD",
            "VMMATE_PERF_DIR",
            "WINEDLLOVERRIDES",
            "WINEDEBUG",
            "LANG",
            "LC_ALL",
            "VMMATE_D3D_LOG",
            "VMMATE_CAPTURE",
            "VMMATE_DEVICES",
            "VMMATE_EGRESS",
            "VMMATE_HOSTNAME",
            "PIPELINES",
            "XVMMATE_PIPELINES",
            "VMMATE_PIPELINES_X",
        ] {
            assert!(!app_only_var(v), "{v} must be in the key");
        }
        let session = e(&[("VMMATE_DISPLAY", "magic"), ("WINEDEBUG", "-all")]);
        let k = launch_key("p", &session, "rust-desktop", None);
        // the launch adds its app-only variables: same key
        let launch = e(&[
            ("WINEDEBUG", "-all"),
            ("VMMATE_PIPELINES", "/e/.vmmate-pipelines"),
            ("VMMATE_BOOT_DESKTOP", "1"),
            ("VMMATE_DISPLAY", "magic"),
        ]);
        assert_eq!(k, launch_key("p", &launch, "rust-desktop", None));
        // a game launch's front ends and NVIDIA identity (PM4, either decision): same key
        for ngx in ["1", "0"] {
            let game = e(&[
                ("VMMATE_DISPLAY", "magic"),
                ("VMMATE_UPSCALE_FRONTENDS", "1"),
                ("VMMATE_UPSCALE_NGX", ngx),
                ("WINEDEBUG", "-all"),
            ]);
            assert_eq!(k, launch_key("p", &game, "rust-desktop", None), "{ngx}");
        }
        // anything else differs: a variable, the profile, services, egress
        let traced = e(&[("VMMATE_DISPLAY", "magic"), ("WINEDEBUG", "err+all,+seh")]);
        assert_ne!(k, launch_key("p", &traced, "rust-desktop", None));
        let hud = e(&[
            ("VMMATE_DISPLAY", "magic"),
            ("WINEDEBUG", "-all"),
            ("VMMATE_HUD", "1"),
        ]);
        assert_ne!(k, launch_key("p", &hud, "rust-desktop", None));
        assert_ne!(k, launch_key("q", &session, "rust-desktop", None));
        assert_ne!(k, launch_key("p", &session, "rust", None));
        assert_ne!(k, launch_key("p", &session, "rust-desktop", Some("steam")));
        // never the run key of the same inputs (domain-separated)
        assert_ne!(k, session_key("p", &session));
    }

    /// e2e launch-adopt / server-log regression (72fd20f5, ddraw-v4): an unnamed launch gets
    /// vmmate's d3d8/ddraw layers, a pre-boot Wine's; the layers (with their log and knobs)
    /// are not in the launch key, so the default launch still adopts. Any other override is.
    #[test]
    fn the_d3d8_ddraw_layers_are_not_in_the_launch_key() {
        let e = |v: &[(&str, &str)]| -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
            v.iter().map(|(a, b)| (a.into(), b.into())).collect()
        };
        let base = "winemenubuilder.exe=d;mshtml=d";
        let preboot = e(&[("VMMATE_DISPLAY", "magic"), ("WINEDLLOVERRIDES", base)]);
        let k = launch_key("p", &preboot, "rust-desktop", None);
        let layered = format!("{base};d3d8=n,b;ddraw=n,b");
        let launch = e(&[
            ("VMMATE_DISPLAY", "magic"),
            ("WINEDLLOVERRIDES", &layered),
            ("VMMATE_D3D_LOG", "C:\\vmmate\\d3d.log"),
            ("VMMATE_D3D8_VSYNC", "1"),
            ("VMMATE_DDRAW_DEBUG", "1"),
        ]);
        assert_eq!(k, launch_key("p", &launch, "rust-desktop", None));
        // one layer only
        let one = format!("{base};ddraw=n,b");
        let only = e(&[
            ("VMMATE_DISPLAY", "magic"),
            ("WINEDLLOVERRIDES", &one),
            ("VMMATE_D3D_LOG", "x"),
        ]);
        assert_eq!(k, launch_key("p", &only, "rust-desktop", None));
        // no other override: the variable goes with them
        let bare = e(&[("VMMATE_DISPLAY", "magic")]);
        let bare_layers = e(&[
            ("VMMATE_DISPLAY", "magic"),
            ("WINEDLLOVERRIDES", "d3d8=n,b;ddraw=n,b"),
            ("VMMATE_D3D_LOG", "x"),
        ]);
        assert_eq!(
            launch_key("p", &bare, "rust-desktop", None),
            launch_key("p", &bare_layers, "rust-desktop", None)
        );
        // vmmate's Direct3D 9 next to the layers: another key
        let with9 = format!("{base};d3d9=n,b;d3d8=n,b;ddraw=n,b");
        let d3d9 = e(&[
            ("VMMATE_DISPLAY", "magic"),
            ("WINEDLLOVERRIDES", &with9),
            ("VMMATE_D3D_LOG", "x"),
        ]);
        assert_ne!(k, launch_key("p", &d3d9, "rust-desktop", None));
        // the log without a layer override stays in the key
        let log = e(&[
            ("VMMATE_DISPLAY", "magic"),
            ("WINEDLLOVERRIDES", base),
            ("VMMATE_D3D_LOG", "x"),
        ]);
        assert_ne!(k, launch_key("p", &log, "rust-desktop", None));
        // the run key is unchanged: a run with the layers never joins a Wine session
        assert_ne!(session_key("p", &preboot), session_key("p", &launch));
    }

    #[test]
    fn marker_round_trip_and_liveness() {
        let d = std::env::temp_dir().join(format!("vmm-warmm-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        let me = std::process::id() as i32;
        let m = Marker {
            session: "s".into(),
            controller_pid: me,
            controller_start: crate::run::process_start(me),
            server_pid: None,
            server_start: None,
        };
        let p = marker_path(&d, "e");
        write_marker(&p, &m).unwrap();
        assert_eq!(read_marker(&p), Some(m.clone()));
        assert!(m.controller_alive());
        let reused = Marker {
            controller_start: Some((1, 2)),
            ..m
        };
        assert!(
            !reused.controller_alive(),
            "a reused pid is not the controller"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
