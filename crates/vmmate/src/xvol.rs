//! XV1 (docs/designs/xvol.md): confined environments whose files lie on an external volume.
//!
//! A confined process is spawned with its macOS responsibility disclaimed (policy.rs
//! DisclaimedExec), so it is its own privacy (TCC) subject. macOS identifies that subject by the
//! executable the self-responsible process runs: the per-build environment host copy
//! `<home>/libexec/envhost-<hash>`, ad-hoc signed in development, so every build is a new
//! subject that holds no grant. Its first open on a removable volume makes macOS ask the person
//! about "envhost-…" and blocks the open until they answer.
//! With `VMMATE_XVOL=1` a spawn that reaches an external volume goes through
//! `vmmate-volumes` (crates/vmmate-xvol): that small, rarely rebuilt helper is the
//! self-responsible process, and the confined tree it forks is attributed to it alone. The
//! person grants it Removable Volumes once; the sandbox profile still decides every path.
//! Without the switch such a spawn is refused before anything starts, so it can neither ask
//! nor hang.

use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// `VMMATE_XVOL=1`: confined spawns on an external volume run under the helper (default off).
pub const SWITCH: &str = "VMMATE_XVOL";
/// An absolute path to the helper to use as it is (development and tests; never the menu-bar
/// app's, which does not pass it).
pub const HELPER_ENV: &str = "VMMATE_XVOL_HELPER";
/// The helper's file name, next to the controller and in `<home>/libexec`.
pub const HELPER_NAME: &str = "vmmate-volumes";
/// The designated requirement scripts/dev-sign.sh gives the helper in a developer build (its
/// fixed identifier and the vmmate-dev identity's leaf certificate): the one the
/// person's Removable Volumes grant is for. A Developer ID build checks its own team instead
/// (`helpersig::verify_volumes`).
pub const DEV_REQUIREMENT: &str = r#"identifier "ai.vmmate.dev.vmmate-volumes" and certificate leaf = H"632cbc277adde171ce06636f77b3b5e924c706d5""#;
/// How long a spawn waits for the helper's child to be confined and attributed to it.
pub const ATTRIBUTION_LIMIT: Duration = Duration::from_secs(10);

unsafe extern "C" {
    /// libquarantine (re-exported by libSystem): the responsible process of `pid`.
    fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
    /// <libproc.h>: the children of `ppid`; returns their count.
    fn proc_listchildpids(
        ppid: libc::pid_t,
        buffer: *mut libc::c_void,
        buffersize: libc::c_int,
    ) -> libc::c_int;
    /// libSystem: a process's kernel code-signing record (xnu `sys/codesign.h`).
    fn csops(
        pid: libc::pid_t,
        ops: libc::c_uint,
        useraddr: *mut libc::c_void,
        usersize: libc::size_t,
    ) -> libc::c_int;
}

/// `CS_GET_TASK_ALLOW` and `CS_DEBUGGED` in a kernel code-signing status.
const CS_GET_TASK_ALLOW: u32 = 0x4;
const CS_DEBUGGED: u32 = 0x1000_0000;

/// Why a controller with kernel code-signing `status` cannot use the helper: the helper runs
/// nothing for a debuggable or debugged parent (with get-task-allow any same-user
/// process may take the parent over), so a controller signed with `scripts/dev-sign.sh
/// --debuggable`, or one a debugger attached to, fails here at once with the fix named instead
/// of the helper's refusal after the spawn.
fn debuggable(status: Option<u32>) -> Option<String> {
    let s = status?;
    (s & (CS_GET_TASK_ALLOW | CS_DEBUGGED) != 0).then(|| {
        format!(
            "this controller is debuggable or was debugged (get-task-allow, scripts/dev-sign.sh --debuggable), and {HELPER_NAME} runs nothing for such a parent: re-sign it with scripts/dev-sign.sh (no --debuggable) for environments on an external volume"
        )
    })
}

fn own_status() -> Option<u32> {
    const CS_OPS_STATUS: libc::c_uint = 0;
    let mut s: u32 = 0;
    // SAFETY: s is writable for 4 bytes; pid 0 is this process.
    let r = unsafe { csops(0, CS_OPS_STATUS, (&raw mut s).cast(), 4) };
    (r == 0).then_some(s)
}

pub fn enabled() -> bool {
    vmmate_brand::var_os(SWITCH).is_some_and(|v| v == "1")
}

/// Kill switch of egress environments on a data root (default on): `0`
/// refuses them as before. On, the egress proxy is given the environment's internal record as
/// its liveness path instead of the folder on the root (it is its own TCC subject).
pub const EGRESS_SWITCH: &str = "VMMATE_XVOL_EGRESS";

/// Whether an egress environment may run from a data root.
pub fn egress_on_roots() -> bool {
    vmmate_brand::var_os(EGRESS_SWITCH).is_none_or(|v| v != "0")
}

/// How a confined spawner starts its processes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// Disclaimed: each process is responsible for itself (every environment on the startup disk).
    Disclaim,
    /// Through the helper at this path (disclaimed itself; the confined tree is its).
    Helper(PathBuf),
}

/// The mount point of `p`, or of its nearest existing ancestor.
pub fn mount_point(p: &Path) -> Option<String> {
    let mut cur = Some(p);
    while let Some(c) = cur {
        if let Some(m) = statfs_mount(c) {
            return Some(m);
        }
        cur = c.parent();
    }
    None
}

fn statfs_mount(p: &Path) -> Option<String> {
    let c = CString::new(p.as_os_str().as_bytes()).ok()?;
    // SAFETY: zeroed plain-data out struct.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid C string and out pointer.
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    // SAFETY: the kernel NUL-terminates f_mntonname inside the array.
    let m = unsafe { CStr::from_ptr(s.f_mntonname.as_ptr()) };
    Some(m.to_string_lossy().into_owned())
}

/// Whether a mount point is internal: the startup disk's volume group (the sealed `/`, its data
/// volume and the other `/System/Volumes/*`), or the volume the user's home is on.
pub fn internal_mount(mount: &str, home_mount: Option<&str>) -> bool {
    mount == "/" || mount.starts_with("/System/Volumes/") || home_mount == Some(mount)
}

/// Whether `p` lies on an external volume (a USB or Thunderbolt disk, a disk image, a network
/// share): opens there pass macOS's volume permission check only for a subject that holds it.
pub fn external(p: &Path) -> bool {
    let home = mount_point(&vmmate_brand::user_home());
    mount_point(p).is_some_and(|m| !internal_mount(&m, home.as_deref()))
}

/// The route for a spawner whose controller-owned paths are `own` (its host copy, in
/// VMMATE_HOME) and whose environment paths are `data`. Pure but for the callbacks (tested).
pub fn route(
    own: &[&Path],
    data: &[&Path],
    is_external: impl Fn(&Path) -> bool,
    enabled: bool,
    helper: impl FnOnce() -> Result<PathBuf>,
) -> Result<Route> {
    if let Some(p) = own.iter().find(|p| is_external(p)) {
        return Err(Error::PolicyViolation(format!(
            "{} is on an external volume: VMMate's own folder (VMMATE_HOME) stays on the startup disk; put environments on the volume through a data root (VMMATE_DATA_ROOTS, docs/designs/data-roots.md)",
            p.display()
        )));
    }
    let Some(p) = data.iter().find(|p| is_external(p)) else {
        return Ok(Route::Disclaim);
    };
    if !enabled {
        return Err(Error::PolicyViolation(format!(
            "{} is on an external volume: Windows programs start there only with {SWITCH}=1, which gives them the volume permission of the {HELPER_NAME} helper (docs/designs/xvol.md); without it macOS would ask about each environment host build and block",
            p.display()
        )));
    }
    helper().map(Route::Helper)
}

/// The helper, installed once per controller process at `<home>/libexec/vmmate-volumes`: one
/// stable path, replaced only when its bytes change, so the person's grant holds across
/// controller builds. Used only with the signature that grant is for (see
/// `helpersig::verify_volumes`): scripts/dev-sign.sh's in a developer build, the release's
/// Developer ID one in a package. Anything else fails closed and names the fix, never a new
/// TCC subject that would ask the person.
pub fn helper() -> Result<PathBuf> {
    if let Some(why) = debuggable(own_status()) {
        return Err(Error::SandboxUnavailable(why));
    }
    static H: OnceLock<std::result::Result<PathBuf, String>> = OnceLock::new();
    H.get_or_init(|| {
        let p = match vmmate_brand::var_os(HELPER_ENV).map(PathBuf::from) {
            Some(p) => {
                eprintln!(
                    "vmmate: {HELPER_ENV}={} replaces the external-volume helper (a development override; its signature is still checked)",
                    p.display()
                );
                if !(p.is_absolute() && p.is_file()) {
                    return Err(format!(
                        "{HELPER_ENV}={} is not an absolute path to a file",
                        p.display()
                    ));
                }
                p
            }
            None => {
                let src = source().ok_or_else(|| {
                    format!(
                        "{SWITCH}=1 but no {HELPER_NAME} next to the controller (build crates/vmmate-xvol, then run scripts/dev-sign.sh)"
                    )
                })?;
                install(&src, &crate::default_home().join("libexec")).map_err(|e| e.to_string())?
            }
        };
        crate::helpersig::verify_volumes(&p).map_err(|e| e.to_string())?;
        Ok(p)
    })
    .clone()
    .map_err(Error::SandboxUnavailable)
}

/// Every path a confined program could exec the helper at (the
/// profile denies process-exec of each, policy.rs `ProfileSpec::render`): the installed copy in
/// `<home>/libexec`, each place [`source`] looks next to the controller, and the
/// [`HELPER_ENV`] override, each as spelled and resolved.
pub fn exec_denied() -> Vec<PathBuf> {
    exec_denied_in(
        &crate::default_home(),
        std::env::current_exe().ok().as_deref(),
        vmmate_brand::var_os(HELPER_ENV).map(PathBuf::from),
    )
}

/// [`exec_denied`] for a controller at `exe` with VMMATE_HOME `home` and override `over`.
pub fn exec_denied_in(home: &Path, exe: Option<&Path>, over: Option<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = vec![home.join("libexec")];
    if let Some(e) = exe {
        dirs.extend(e.parent().map(Path::to_path_buf));
        dirs.extend(
            std::fs::canonicalize(e)
                .ok()
                .and_then(|r| r.parent().map(Path::to_path_buf)),
        );
    }
    let candidates = dirs
        .iter()
        .flat_map(|d| [d.join(HELPER_NAME), d.join("../Helpers").join(HELPER_NAME)])
        .chain(over.filter(|p| p.is_absolute()));
    let mut out = std::collections::BTreeSet::new();
    for c in candidates {
        if !c.components().any(|x| x == std::path::Component::ParentDir) {
            out.insert(c.clone());
        }
        out.insert(crate::policy::real_path(&c));
    }
    out.into_iter().collect()
}

/// The helper next to this executable (or the one it links to), or in a bundle's Helpers.
fn source() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let real = std::fs::canonicalize(&exe).ok();
    let dirs = [exe.parent(), real.as_deref().and_then(Path::parent)];
    dirs.into_iter()
        .flatten()
        .flat_map(|d| [d.join(HELPER_NAME), d.join("../Helpers").join(HELPER_NAME)])
        .find(|p| p.is_file())
}

/// Copy `src` to `dir/vmmate-volumes` unless a regular file with the same bytes is there.
pub fn install(src: &Path, dir: &Path) -> Result<PathBuf> {
    let dst = dir.join(HELPER_NAME);
    let want = std::fs::read(src).map_err(|e| Error::io_path("read", src, e))?;
    let same = std::fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_file())
        && std::fs::read(&dst).is_ok_and(|have| have == want);
    if same {
        return Ok(dst);
    }
    std::fs::create_dir_all(dir).map_err(|e| Error::io_path("create", dir, e))?;
    let tmp = dir.join(format!(".{HELPER_NAME}-{}", crate::env::new_id()));
    // bytes only: no quarantine attribute (crate::util::copy_program)
    if let Err(e) = crate::util::copy_program(src, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::io_path("copy helper to", &tmp, e));
    }
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::io_path("rename", &dst, e));
    }
    if std::fs::read(&dst).map_err(|e| Error::io_path("read", &dst, e))? != want {
        return Err(Error::SandboxUnavailable(format!(
            "{} changed while it was installed",
            dst.display()
        )));
    }
    Ok(dst)
}

fn responsible(pid: i32) -> i32 {
    // SAFETY: a plain query.
    unsafe { responsibility_get_pid_responsible_for_pid(pid) }
}

fn children(pid: i32) -> Vec<i32> {
    let mut buf = [0 as libc::pid_t; 8];
    // SAFETY: buf is writable for its size in bytes.
    let n = unsafe {
        proc_listchildpids(
            pid,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as libc::c_int,
        )
    };
    buf[..(n.max(0) as usize).min(buf.len())].to_vec()
}

/// The confined process a helper `child` started: its child once that is sandboxed and
/// attributed to the helper, which must be responsible for itself. Anything else within
/// `limit` kills the helper's session and fails closed. Every spawn under the helper goes
/// through it (`policy::ConfinedCommand::spawn`).
pub fn confined_child(child: &mut std::process::Child, limit: Duration) -> Result<i32> {
    let h = child.id() as i32;
    let deadline = Instant::now() + limit;
    let why = loop {
        // first, without reaping: a helper that exited is not asked about (its pid is a zombie's)
        match crate::run::exited_unreaped(h) {
            // the program ran and ended before it was seen, or the helper refused to start it
            Some(true) => return ended_early(child, h),
            Some(false) => {}
            None => break "the helper cannot be waited for",
        }
        if responsible(h) != h {
            // a helper that exited just after the check above reads as not responsible: it is
            // the early end, not a failure
            if crate::run::exited_unreaped(h) == Some(true) {
                return ended_early(child, h);
            }
            break "the helper is not responsible for itself";
        }
        if let Some(k) = children(h)
            .into_iter()
            .find(|&k| crate::run::sandboxed(k) == Some(true) && responsible(k) == h)
        {
            return Ok(k);
        }
        if Instant::now() >= deadline {
            break "no confined child of the helper in time";
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    // SAFETY: our own child's session (spawned with setsid) and the child itself.
    unsafe {
        libc::kill(-h, libc::SIGKILL);
        libc::kill(h, libc::SIGKILL);
    }
    let _ = child.wait();
    Err(Error::SandboxUnavailable(format!("{HELPER_NAME}: {why}")))
}

/// A helper `h` (our unreaped child) that exited before its confined child was seen: the
/// program ran and ended, and nothing of it is left to check or signal, so the helper's status
/// is the program's; or the helper refused to start it (not responsible for itself, an argument
/// shape it does not run, a parent that is not the controller), which it says by dying of
/// SIGUSR2 (crates/vmmate-xvol main.rs): a sandbox error, never an exit status of the program.
fn ended_early(child: &mut std::process::Child, h: i32) -> Result<i32> {
    // SAFETY: an all-zero siginfo_t is valid; waitid fills it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: our own exited child; WNOWAIT leaves it unreaped, WNOHANG never blocks.
    let r = unsafe {
        libc::waitid(
            libc::P_PID,
            h as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    let refused = r == 0
        && info.si_pid == h
        && matches!(info.si_code, libc::CLD_KILLED | libc::CLD_DUMPED)
        && info.si_status == libc::SIGUSR2;
    if !refused {
        return Ok(h);
    }
    let _ = child.wait();
    Err(Error::SandboxUnavailable(format!(
        "{HELPER_NAME} refused to start the program (its reason is on the program's standard error)"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_mounts_are_the_startup_group_and_the_homes() {
        assert!(internal_mount("/", None));
        assert!(internal_mount("/System/Volumes/Data", None));
        assert!(internal_mount(
            "/System/Volumes/Preboot",
            Some("/System/Volumes/Data")
        ));
        assert!(!internal_mount(
            "/Volumes/External SSD",
            Some("/System/Volumes/Data")
        ));
        assert!(
            !internal_mount("/Volumes/Data", None),
            "a volume named like the data volume"
        );
        assert!(!internal_mount("/System/VolumesX", None));
        // a home on its own volume counts as internal: everything of the user is there
        assert!(internal_mount("/Volumes/Users", Some("/Volumes/Users")));
    }

    #[test]
    fn this_machines_temp_and_home_are_internal() {
        for p in [
            std::env::temp_dir(),
            vmmate_brand::user_home(),
            PathBuf::from("/usr/bin"),
        ] {
            assert!(!external(&p), "{}: {:?}", p.display(), mount_point(&p));
        }
        // a path that does not exist yet goes by its nearest existing ancestor
        let p = std::env::temp_dir().join("xv1-missing/a/b");
        assert_eq!(mount_point(&p), mount_point(&std::env::temp_dir()));
    }

    fn ext(p: &Path) -> bool {
        p.starts_with("/Volumes/X9")
    }

    #[test]
    fn a_debuggable_controller_gets_no_helper_and_is_told_why() {
        assert_eq!(debuggable(None), None);
        assert_eq!(debuggable(Some(0x1 | 0x1_0000 | 0x2000)), None);
        for s in [
            CS_GET_TASK_ALLOW,
            CS_DEBUGGED,
            0x1 | 0x1_0000 | CS_GET_TASK_ALLOW,
        ] {
            let why = debuggable(Some(s)).unwrap();
            assert!(why.contains("--debuggable"), "{why}");
        }
    }

    #[test]
    fn route_keeps_the_startup_disk_disclaimed_and_never_looks_for_the_helper() {
        let r = route(
            &[Path::new("/h/libexec/envhost-1")],
            &[Path::new("/h/prefixes/e1"), Path::new("/e/ref1")],
            ext,
            true,
            || panic!("no helper needed"),
        );
        assert_eq!(r.unwrap(), Route::Disclaim);
    }

    #[test]
    fn route_refuses_an_external_env_without_the_switch_before_anything_starts() {
        let r = route(
            &[Path::new("/h/libexec/envhost-1")],
            &[Path::new("/Volumes/X9/vmmate/prefixes/e1")],
            ext,
            false,
            || panic!("off: the helper is never looked for"),
        );
        let e = r.unwrap_err();
        assert!(
            matches!(&e, Error::PolicyViolation(m) if m.contains(SWITCH) && m.contains("prefixes/e1")),
            "{e}"
        );
    }

    #[test]
    fn route_takes_the_helper_for_an_external_env_with_the_switch() {
        let r = route(
            &[Path::new("/h/libexec/envhost-1")],
            &[
                Path::new("/e/ref1"),
                Path::new("/Volumes/X9/vmmate/prefixes/e1"),
            ],
            ext,
            true,
            || Ok(PathBuf::from("/h/libexec/vmmate-volumes")),
        );
        assert_eq!(
            r.unwrap(),
            Route::Helper("/h/libexec/vmmate-volumes".into())
        );
        // a missing helper fails the spawner, never falls back to the disclaimed route
        let r = route(&[], &[Path::new("/Volumes/X9/p")], ext, true, || {
            Err(Error::SandboxUnavailable("no helper".into()))
        });
        assert!(matches!(r, Err(Error::SandboxUnavailable(_))));
    }

    #[test]
    fn route_refuses_a_home_on_an_external_volume_even_with_the_switch() {
        for on in [false, true] {
            let r = route(
                &[Path::new("/Volumes/X9/vmmate/home/libexec/envhost-1")],
                &[Path::new("/Volumes/X9/vmmate/home/prefixes/e1")],
                ext,
                on,
                || Ok(PathBuf::from("/x")),
            );
            assert!(
                matches!(&r, Err(Error::PolicyViolation(m)) if m.contains("VMMATE_HOME")),
                "{r:?}"
            );
        }
    }

    /// A "helper" that never gets a confined child (here not even responsible for itself, or
    /// with nothing sandboxed under it) is killed with its group and the spawn refused.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a plain test child standing in for a helper"
    )]
    fn a_helper_without_a_confined_child_is_killed_and_refused() {
        use std::os::unix::process::CommandExt;
        let mut c = std::process::Command::new("/usr/bin/yes")
            .stdout(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let h = c.id() as i32;
        let e = confined_child(&mut c, Duration::from_secs(1)).unwrap_err();
        assert!(
            matches!(&e, Error::SandboxUnavailable(m) if m.starts_with(HELPER_NAME)),
            "{e}"
        );
        assert!(crate::run::process_start(h).is_none(), "killed and reaped");
    }

    /// A helper that ended before its child was seen is the program's status,
    /// exit 126 included, unless it died of SIGUSR2, its refusal: a sandbox error.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "plain test children standing in for a helper"
    )]
    fn a_helper_refusal_is_a_sandbox_error_and_an_exit_status_is_not() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let ended = |script: &str| {
            let c = std::process::Command::new("/bin/sh")
                .args(["-c", script])
                .process_group(0)
                .spawn()
                .unwrap();
            let h = c.id() as i32;
            let t = Instant::now();
            while crate::run::exited_unreaped(h) != Some(true) {
                assert!(t.elapsed() < Duration::from_secs(5), "{script} did not end");
                std::thread::sleep(Duration::from_millis(5));
            }
            (c, h)
        };
        let (mut c, h) = ended("exit 126");
        assert_eq!(confined_child(&mut c, Duration::from_secs(1)).unwrap(), h);
        assert_eq!(c.wait().unwrap().code(), Some(126));
        let (mut c, h) = ended("kill -USR2 $$");
        let e = confined_child(&mut c, Duration::from_secs(1)).unwrap_err();
        assert!(
            matches!(&e, Error::SandboxUnavailable(m) if m.contains("refused")),
            "{e}"
        );
        assert!(crate::run::process_start(h).is_none(), "reaped");
        assert_eq!(
            c.try_wait().unwrap().and_then(|s| s.signal()),
            Some(libc::SIGUSR2)
        );
    }

    #[test]
    fn every_place_the_helper_is_installed_or_found_is_denied_as_spelled_and_resolved() {
        let d = std::env::temp_dir().join(format!("xv1-denied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("real/bin")).unwrap();
        std::fs::create_dir_all(d.join("home/libexec")).unwrap();
        std::fs::write(d.join("real/bin/vmmate"), b"").unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
        let r = crate::policy::real_path(&d);
        let got = exec_denied_in(
            &d.join("home"),
            Some(&d.join("link/bin/vmmate")),
            Some(PathBuf::from("/opt/x/vmmate-volumes")),
        );
        for want in [
            d.join("home/libexec/vmmate-volumes"),
            r.join("home/libexec/vmmate-volumes"),
            d.join("link/bin/vmmate-volumes"),
            r.join("real/bin/vmmate-volumes"),
            r.join("real/Helpers/vmmate-volumes"),
            PathBuf::from("/opt/x/vmmate-volumes"),
        ] {
            assert!(got.contains(&want), "{} not in {got:?}", want.display());
        }
        assert!(
            got.iter().all(|p| p.is_absolute()
                && !p.components().any(|c| c == std::path::Component::ParentDir)),
            "{got:?}"
        );
        // a relative override names nothing the sandbox could match
        assert!(
            !exec_denied_in(&d.join("home"), None, Some("vmmate-volumes".into()))
                .iter()
                .any(|p| p.is_relative())
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_copies_once_replaces_changed_bytes_and_links() {
        let d = std::env::temp_dir().join(format!("xv1-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let src = d.join("src");
        std::fs::write(&src, b"helper v1").unwrap();
        let lib = d.join("libexec");
        let p = install(&src, &lib).unwrap();
        assert_eq!(p, lib.join(HELPER_NAME));
        assert_eq!(std::fs::read(&p).unwrap(), b"helper v1");
        let ino = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
        let first = ino(&p);
        install(&src, &lib).unwrap();
        assert_eq!(ino(&p), first, "same bytes: kept, not rewritten");
        std::fs::write(&src, b"helper v2").unwrap();
        install(&src, &lib).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"helper v2");
        // a link planted at the helper's path is replaced by a regular file, never followed
        let other = d.join("other");
        std::fs::write(&other, b"helper v2").unwrap();
        std::fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(&other, &p).unwrap();
        install(&src, &lib).unwrap();
        assert!(std::fs::symlink_metadata(&p).unwrap().file_type().is_file());
        assert_eq!(std::fs::read(&other).unwrap(), b"helper v2");
        let _ = std::fs::remove_dir_all(&d);
    }
}
