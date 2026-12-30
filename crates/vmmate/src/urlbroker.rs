//! The URL broker (block U1, docs/designs/url-broker.md): a Windows app's https link, or a
//! launcher's browser sign-in, reaches the Mac's default browser, and the launcher's loopback
//! callback comes back to it. With `VMMATE_URL_BROKER` unset, a broker runs only for an
//! environment the person made with internet on, where every link asks (`Runtime::web_links_ask`);
//! `=0` turns it off everywhere and `=1` on everywhere.
//!
//! One broker per environment, the controller's own binary (`vmmate __url-broker`), outside the
//! sandbox like the egress proxy, started before the environment's processes. It listens on the
//! environment's loopback-namespace name for TCP port [`BROKER_PORT`] (`<server dir>/lo/t4-1`),
//! which is what the patched winebrowser reaches when it connects to 127.0.0.1:1
//! (`VMMATE_URLBROKER=1`). Parsing, policy, rate limits, the relay and the log are
//! vmmate-urlbroker's; this module starts the broker and gives it the Mac: LaunchServices
//! (`LSOpenCFURLRef`) and a CoreFoundation alert (`CFUserNotificationDisplayAlert`).

use std::cell::Cell;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use vmmate_urlbroker::launchers;
use vmmate_urlbroker::netns::tcp_name;
use vmmate_urlbroker::relay::{Guest, Limits};
use vmmate_urlbroker::server::{self, Broker, Config, Mac};
use vmmate_urlbroker::testprofile::{self, TestProfile};

use crate::error::{Error, Result};

/// The controller's switch: unset, a broker runs only for an environment the person made with
/// internet on, where every link asks (`Runtime::web_links_ask`); `=0` turns it off everywhere,
/// `=1` on everywhere.
pub const SWITCH: &str = "VMMATE_URL_BROKER";
/// The variable naming the broker's port to the engine (winebrowser lane patch).
pub const GUEST_ENV: &str = "VMMATE_URLBROKER";
/// The argument that makes the VMMate binary a URL broker (not for users).
pub const BROKER_ARG: &str = "__url-broker";
/// The TCP port winebrowser connects to inside the environment (tcpmux: no Windows app binds it).
pub const BROKER_PORT: u16 = 1;
/// Exit status of a broker that found another one running for its environment.
pub const EXIT_ANOTHER: i32 = 3;
const LOCK_NAME: &str = "broker.lock";
/// The broker's socket identity (`<dev> <ino>`), written once it listens.
const SOCKET_ID: &str = "broker.socket-id";
const STOP_NAME: &str = "broker.stop";
/// Held by one `ensure` at a time, across controller processes and threads.
const ENSURE_LOCK: &str = "ensure.lock";
/// How long an `ensure` waits for another one to finish (one takes at most about 12 s).
const ENSURE_WAIT: Duration = Duration::from_secs(15);
/// A broker whose environment has had no wineserver for this long ends.
const NO_SERVER_GRACE: Duration = Duration::from_secs(30);

/// The broker's state when [`SWITCH`] is neither `0` nor `1`. The flip to true is an explicit
/// decision, asked only once every gate of url-broker.md §14 (the readiness checklist) is done.
pub const DEFAULT_ON: bool = false;

/// Whether the switch is on in this controller.
pub fn switch_on() -> bool {
    switch_value(std::env::var(SWITCH).ok().as_deref(), DEFAULT_ON)
}

/// Whether the switch is on in this controller, or `wanted` when the switch is neither `0` nor
/// `1`.
pub fn switch_on_or(wanted: bool) -> bool {
    switch_value(std::env::var(SWITCH).ok().as_deref(), DEFAULT_ON || wanted)
}

/// `VMMATE_URL_BROKER=1` is on and `=0` off whatever the default; anything else is `default_on`.
fn switch_value(v: Option<&str>, default_on: bool) -> bool {
    match v {
        Some("1") => true,
        Some("0") => false,
        _ => default_on,
    }
}

/// The broker's directory for an environment (outside every environment; no guest writes it).
pub fn broker_dir(home: &Path, env: &str) -> PathBuf {
    home.join("urlbroker").join(env)
}

fn open_lock(dir: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(LOCK_NAME))
}

/// Take `dir`'s ensure lock (released when the file is dropped): two concurrent ensures, from two
/// controller calls, would otherwise both start a broker and the second would remove the first
/// one's socket record, so neither saw it serve (the exit 3 case). [`remove`] takes it
/// too; a lock whose file it removed meanwhile is not the directory's any more and is taken again,
/// and once the directory is gone the open fails.
fn ensure_lock(dir: &Path) -> Result<File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = dir.join(ENSURE_LOCK);
    let t = Instant::now();
    loop {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| Error::io_path("open", &path, e))?;
        // SAFETY: flock on a descriptor we own; the lock goes with the file.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            let held = f.metadata().map_err(|e| Error::io_path("stat", &path, e))?;
            let now = std::fs::symlink_metadata(&path);
            if now.is_ok_and(|m| m.dev() == held.dev() && m.ino() == held.ino()) {
                return Ok(f);
            }
            continue;
        }
        if t.elapsed() > ENSURE_WAIT {
            return Err(Error::io(
                "URL broker",
                io::Error::other("another start of this environment's broker did not finish"),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// True while a broker holds `dir`'s lock.
fn running(dir: &Path) -> bool {
    let Ok(f) = open_lock(dir) else {
        return false;
    };
    // SAFETY: flock on a descriptor we own; the shared lock goes with the file.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
}

/// True when the running broker's recorded socket is still the name in the server directory (a
/// guest that replaced the name made the broker leave; it ends within a second).
fn serving(dir: &Path, guest: &Guest) -> bool {
    let name = tcp_name(BROKER_PORT, false);
    let Some((dev, ino)) = guest.socket_id(&name) else {
        return false;
    };
    std::fs::read_to_string(dir.join(SOCKET_ID)).is_ok_and(|s| s.trim() == format!("{dev} {ino}"))
}

/// Return the port of this environment's running URL broker if it is already running and serving
/// `server_dir`; never creates directories or starts a broker.
pub fn running_port(home: &Path, env: &str, server_dir: &Path) -> Option<u16> {
    let dir = broker_dir(home, env);
    if !dir.join(LOCK_NAME).exists() || !running(&dir) {
        return None;
    }
    let guest = Guest::open(server_dir).ok()?;
    serving(&dir, &guest).then_some(BROKER_PORT)
}

/// Make [`running_port`] see a running broker for `env` serving `server_dir`; keeping the
/// returned lock file and listener alive keeps it running (tests).
#[cfg(test)]
pub(crate) fn pretend_running(
    home: &Path,
    env: &str,
    server_dir: &Path,
) -> (File, std::os::unix::net::UnixListener) {
    let dir = broker_dir(home, env);
    std::fs::create_dir_all(&dir).unwrap();
    let lock = open_lock(&dir).unwrap();
    // SAFETY: flock on a descriptor we own; held until the caller drops the returned file.
    let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(rc, 0);
    let guest = Guest::open(server_dir).unwrap();
    let name = tcp_name(BROKER_PORT, false);
    let listener = guest.bind(&name).unwrap();
    let (dev, ino) = guest.socket_id(&name).unwrap();
    std::fs::write(dir.join(SOCKET_ID), format!("{dev} {ino}")).unwrap();
    (lock, listener)
}

/// Stop the environment's broker (waiting up to 2 s) and remove its directory (env_destroy).
pub fn remove(home: &Path, env: &str) {
    let dir = broker_dir(home, env);
    if !dir.is_dir() {
        return;
    }
    // no ensure of this environment runs while its folder goes; without the
    // lock the broker is still stopped, and only the folder stays
    let no_ensure = ensure_lock(&dir);
    if let Err(e) = &no_ensure {
        eprintln!("vmmate: environment {env}: URL broker: {e}; stopping it, keeping its folder");
    }
    if running(&dir) {
        let _ = std::fs::write(dir.join(STOP_NAME), b"stop");
        let t = Instant::now();
        while running(&dir) && t.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    // one busy in a prompt keeps its stop request until it ends; its folder goes at the next
    // destroy or with the next environment of this id
    if no_ensure.is_ok() && !running(&dir) {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Make sure the environment's broker runs and serves its socket; returns the port for
/// [`GUEST_ENV`]. `wineserver` is the engine's wineserver executable (the broker relays only to
/// sockets that process made), `vendor` the environment's egress mode name and `hosts` that
/// mode's list. `test`: the fake OAuth test profile ([`testprofile::from_env`]; None in a shipped
/// build), passed to the broker as [`testprofile::ARG`].
#[allow(
    clippy::too_many_arguments,
    reason = "each is one fact of the environment the broker serves"
)]
pub fn ensure(
    home: &Path,
    env: &str,
    env_dir: &Path,
    server_dir: &Path,
    wineserver: &Path,
    vendor: Option<&str>,
    hosts: &[&str],
    test: Option<TestProfile>,
) -> Result<u16> {
    let dir = broker_dir(home, env);
    std::fs::create_dir_all(&dir).map_err(|e| Error::io_path("create", &dir, e))?;
    let _one_at_a_time = ensure_lock(&dir)?;
    crate::env::ensure_wine_tmp_root()?;
    // SAFETY: getuid has no preconditions and cannot fail.
    crate::env::ensure_private_dir(server_dir, unsafe { libc::getuid() })?;
    let guest = Guest::open(server_dir).map_err(|e| Error::io_path("open", server_dir, e))?;
    if running(&dir) {
        // one still starting or binding again (at most once a second) serves soon
        let t = Instant::now();
        while !serving(&dir, &guest) && t.elapsed() < Duration::from_millis(1500) {
            std::thread::sleep(Duration::from_millis(20));
        }
        if serving(&dir, &guest) {
            return Ok(BROKER_PORT);
        }
        // a broker of an earlier server directory, or one whose name was taken: it stops
        let _ = std::fs::write(dir.join(STOP_NAME), b"stop");
        let t = Instant::now();
        while running(&dir) && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = std::fs::remove_file(dir.join(STOP_NAME));
    let _ = std::fs::remove_file(dir.join(SOCKET_ID));
    let exe = crate::envhost::host_exe().ok_or_else(|| {
        Error::InvalidArgument(
            "the URL broker needs the vmmate binary (vmmate __url-broker)".into(),
        )
    })?;
    let exe = crate::envhost::install_copy(home, exe)?;
    let err_path = dir.join("broker.err");
    let err = File::create(&err_path).map_err(|e| Error::io_path("create", &err_path, e))?;
    #[allow(
        clippy::disallowed_methods,
        reason = "the controller's own broker, outside every sandbox by design (url-broker.md); no guest input on its command line"
    )]
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg(BROKER_ARG)
        .arg("--server-dir")
        .arg(crate::policy::real_path(server_dir))
        .arg("--dir")
        .arg(&dir)
        .arg("--env")
        .arg(env)
        .arg("--wineserver")
        .arg(wineserver);
    // The launcher profile: the environment's vendor (its egress mode, fixed at env_create) when
    // the vendor's launcher is installed at its pinned path (a per-user path under this Mac
    // user's name, as Wine names the profile folder; never a name read from the guest).
    let user = std::env::var("USER").ok();
    if let Some(l) =
        vendor.and_then(|v| launchers::installed(v, &env_dir.join("drive_c"), user.as_deref()))
    {
        cmd.arg("--launcher")
            .arg(l.id)
            .arg("--hosts")
            .arg(hosts.join(","));
    }
    if let Some(t) = test {
        cmd.arg(testprofile::ARG).arg(t.port().to_string());
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(err);
    // A new session, and no privacy (TCC) rights of the launcher: the broker serves guest
    // requests, so a compromise of it must not gain them (crate::policy::disclaim_exec).
    let argv = crate::policy::command_argv(&cmd);
    crate::policy::disclaim_exec(&mut cmd, &exe, &argv, &crate::policy::inherited_env(), true);
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::io_path("start URL broker", &exe, e))?;
    let t = Instant::now();
    while !serving(&dir, &guest) {
        if let Ok(Some(st)) = child.try_wait() {
            // a broker that no ensure started (ensure_lock serialises the controller's own) took
            // the lock meanwhile: it serves
            if st.code() == Some(EXIT_ANOTHER) && running(&dir) {
                let t = Instant::now();
                while !serving(&dir, &guest) && t.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if serving(&dir, &guest) {
                    return Ok(BROKER_PORT);
                }
            }
            return Err(Error::io(
                "URL broker",
                io::Error::other(format!(
                    "exited at start ({st}); see {}",
                    err_path.display()
                )),
            ));
        }
        if t.elapsed() > Duration::from_secs(5) {
            return Err(Error::io(
                "URL broker",
                io::Error::other("did not start in 5 s"),
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Reap it whenever it ends (a long-running controller must not collect zombies).
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(BROKER_PORT)
}

struct Opts {
    server_dir: PathBuf,
    wineserver: PathBuf,
    dir: PathBuf,
    env: String,
    launcher: Option<&'static launchers::Launcher>,
    hosts: Vec<String>,
    test: Option<TestProfile>,
}

fn parse_opts(args: &[String]) -> Option<Opts> {
    let (mut server_dir, mut wineserver, mut dir, mut env, mut launcher, mut hosts) =
        (None, None, None, None, None, Vec::new());
    let mut test = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let v = it.next()?;
        match a.as_str() {
            "--server-dir" => server_dir = Some(PathBuf::from(v)),
            "--wineserver" => wineserver = Some(PathBuf::from(v)),
            "--dir" => dir = Some(PathBuf::from(v)),
            "--env" => env = Some(v.clone()),
            "--launcher" => launcher = Some(launchers::by_id(v)?),
            "--hosts" => {
                hosts = v
                    .split(',')
                    .filter(|h| !h.is_empty())
                    .map(String::from)
                    .collect()
            }
            // a build without the profile logs once and ignores it
            testprofile::ARG => test = testprofile::from_arg(v),
            _ => return None,
        }
    }
    Some(Opts {
        server_dir: server_dir?,
        wineserver: wineserver?,
        dir: dir?,
        env: env.filter(|e| crate::grants::valid_env_id(e))?,
        launcher,
        hosts,
        test,
    })
}

/// `vmmate __url-broker --server-dir <d> --wineserver <exe> --dir <broker dir> --env <id> [--launcher <vendor> --hosts <h,...>]`.
pub fn broker_main(args: &[String]) -> i32 {
    let Some(o) = parse_opts(args) else {
        eprintln!(
            "usage: vmmate {BROKER_ARG} --server-dir <dir> --wineserver <exe> --dir <dir> --env <id> [--launcher <vendor> --hosts <h,...>]"
        );
        return 2;
    };
    match serve(o) {
        Ok(()) => 0,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => EXIT_ANOTHER,
        Err(e) => {
            eprintln!("vmmate URL broker: {e}");
            1
        }
    }
}

fn serve(o: Opts) -> io::Result<()> {
    let lock = open_lock(&o.dir)?;
    // SAFETY: flock on a descriptor we own; held for the broker's life.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let guest = Arc::new(Guest::open(&o.server_dir)?.expecting_server(&o.wineserver)?);
    let name = tcp_name(BROKER_PORT, false);
    let cfg = Config {
        env: o.env,
        log: o.dir.join("broker.jsonl"),
        launcher: o.launcher,
        hosts: o.hosts,
        relay: Limits::default(),
        test: o.test,
    };
    let broker = Broker::new(cfg, guest.clone(), Arc::new(MacOs));
    let server_seen = Cell::new(Instant::now());
    let stop_file = o.dir.join(STOP_NAME);
    let ended = || {
        if stop_file.exists() {
            return true;
        }
        if guest.lock_holder().is_some() {
            server_seen.set(Instant::now());
        }
        server_seen.get().elapsed() > NO_SERVER_GRACE
    };
    // Supervised: a new wineserver session clears the namespace's names (the profile denies
    // removing this one) and a name may be gone or replaced anyway; the broker
    // then binds it again, at most once a second, instead of ending (the next launch found it
    // running and never restarted it).
    let mut r = Ok(());
    let mut last_bind: Option<Instant> = None;
    while !ended() {
        if let Some(t) = last_bind {
            let wait = Duration::from_secs(1).saturating_sub(t.elapsed());
            std::thread::sleep(wait);
        }
        last_bind = Some(Instant::now());
        let listener = match guest.bind(&name) {
            Ok(l) => l,
            Err(e) => {
                r = Err(e);
                continue;
            }
        };
        let Some(id) = guest.socket_id(&name) else {
            continue;
        };
        if let Err(e) = std::fs::write(o.dir.join(SOCKET_ID), format!("{} {}", id.0, id.1)) {
            r = Err(e);
            continue;
        }
        r = server::serve(&listener, &broker, &|| {
            ended() || guest.socket_id(&name) != Some(id)
        });
    }
    let _ = std::fs::remove_file(o.dir.join(SOCKET_ID));
    drop(lock);
    r
}

/// The Mac side: LaunchServices and CoreFoundation alerts.
struct MacOs;

#[cfg(target_os = "macos")]
pub(crate) mod cf {
    use std::ffi::c_void;

    pub type CFTypeRef = *const c_void;
    pub type CFStringRef = *const c_void;
    pub type CFURLRef = *const c_void;
    pub type CFAllocatorRef = *const c_void;
    pub type CFOptionFlags = usize;
    pub type CFTimeInterval = f64;
    pub type SInt32 = i32;
    pub type OSStatus = i32;
    pub const UTF8: u32 = 0x0800_0100;
    pub const ALERT_CAUTION: CFOptionFlags = 2;
    pub const ALERT_NOTE: CFOptionFlags = 1;
    pub const RESPONSE_MASK: CFOptionFlags = 3;
    pub const RESPONSE_ALTERNATE: CFOptionFlags = 1;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            len: isize,
            encoding: u32,
            external: bool,
        ) -> CFStringRef;
        pub fn CFURLCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            len: isize,
            encoding: u32,
            base: CFURLRef,
        ) -> CFURLRef;
        pub fn CFRelease(cf: CFTypeRef);
        pub fn CFUserNotificationDisplayAlert(
            timeout: CFTimeInterval,
            flags: CFOptionFlags,
            icon: CFURLRef,
            sound: CFURLRef,
            localization: CFURLRef,
            header: CFStringRef,
            message: CFStringRef,
            default_button: CFStringRef,
            alternate_button: CFStringRef,
            other_button: CFStringRef,
            response: *mut CFOptionFlags,
        ) -> SInt32;
        pub fn CFUserNotificationDisplayNotice(
            timeout: CFTimeInterval,
            flags: CFOptionFlags,
            icon: CFURLRef,
            sound: CFURLRef,
            localization: CFURLRef,
            header: CFStringRef,
            message: CFStringRef,
            default_button: CFStringRef,
        ) -> SInt32;
    }

    pub type CFArrayRef = *const c_void;
    pub type CFBundleRef = *const c_void;
    pub type CFErrorRef = *const c_void;
    pub type CFIndex = isize;
    /// kLSRolesAll
    pub const ROLES_ALL: u32 = 0xFFFF_FFFF;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFArrayGetCount(a: CFArrayRef) -> CFIndex;
        pub fn CFBundleCreate(alloc: CFAllocatorRef, url: CFURLRef) -> CFBundleRef;
        pub fn CFBundleGetIdentifier(b: CFBundleRef) -> CFStringRef;
        pub fn CFStringGetCString(
            s: CFStringRef,
            buf: *mut std::ffi::c_char,
            size: CFIndex,
            enc: u32,
        ) -> bool;
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        pub fn LSOpenCFURLRef(url: CFURLRef, out: *mut CFURLRef) -> OSStatus;
        pub fn LSCopyDefaultApplicationURLForURL(
            url: CFURLRef,
            roles: u32,
            err: *mut CFErrorRef,
        ) -> CFURLRef;
        pub fn LSCopyApplicationURLsForBundleIdentifier(
            id: CFStringRef,
            err: *mut CFErrorRef,
        ) -> CFArrayRef;
    }

    pub type SecStaticCodeRef = *const c_void;
    pub type SecRequirementRef = *const c_void;
    /// kSecCSDefaultFlags
    pub const CS_DEFAULT: u32 = 0;
    /// kSecCSCheckAllArchitectures | kSecCSStrictValidate
    pub const CS_CHECK: u32 = (1 << 0) | (1 << 4);

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFArrayGetValueAtIndex(a: CFArrayRef, i: CFIndex) -> *const c_void;
        pub fn CFURLGetFileSystemRepresentation(
            url: CFURLRef,
            resolve_against_base: bool,
            buf: *mut u8,
            len: CFIndex,
        ) -> bool;
        pub fn CFURLCreateFromFileSystemRepresentation(
            alloc: CFAllocatorRef,
            buf: *const u8,
            len: CFIndex,
            is_directory: bool,
        ) -> CFURLRef;
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        pub fn SecStaticCodeCreateWithPath(
            path: CFURLRef,
            flags: u32,
            code: *mut SecStaticCodeRef,
        ) -> OSStatus;
        pub fn SecRequirementCreateWithString(
            text: CFStringRef,
            flags: u32,
            req: *mut SecRequirementRef,
        ) -> OSStatus;
        pub fn SecStaticCodeCheckValidity(
            code: SecStaticCodeRef,
            flags: u32,
            req: SecRequirementRef,
        ) -> OSStatus;
    }

    /// An owned CFString (released on drop).
    pub struct Str(pub CFStringRef);

    impl Str {
        pub fn new(s: &str) -> Option<Self> {
            // SAFETY: s is valid for its length; a null allocator is the default one.
            let r = unsafe {
                CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, UTF8, false)
            };
            (!r.is_null()).then_some(Str(r))
        }
    }

    impl Drop for Str {
        fn drop(&mut self) {
            // SAFETY: an object this wrapper created and owns.
            unsafe { CFRelease(self.0) }
        }
    }
}

/// Run `prog` with `args` in the broker's environment and wait for it, with stdin, stdout and
/// stderr on /dev/null and no other descriptor of the broker (POSIX_SPAWN_CLOEXEC_DEFAULT). On
/// macOS a relay's listener is not close-on-exec for a moment after its socket() (no
/// SOCK_CLOEXEC; `vmmate_urlbroker::relay`'s new_socket): a child spawned in that moment kept
/// 127.0.0.1:P open until it exited, so late connects hung and the next start was Busy.
/// Signals as `Command` leaves them: none blocked, SIGPIPE at its default.
#[cfg(target_os = "macos")]
fn run_quiet(
    prog: &std::ffi::CStr,
    args: &[&std::ffi::OsStr],
) -> io::Result<std::process::ExitStatus> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::ExitStatusExt;
    let args = args
        .iter()
        .map(|a| {
            CString::new(a.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut argv: Vec<*mut libc::c_char> = std::iter::once(prog)
        .chain(args.iter().map(CString::as_c_str))
        .map(|a| a.as_ptr().cast_mut())
        .collect();
    argv.push(std::ptr::null_mut());
    let env = std::env::vars_os()
        .filter(|(k, _)| {
            k.to_str()
                .is_none_or(|s| !crate::runtime::is_agent_internet_test_var(s))
        })
        .map(|(k, v)| {
            let mut kv = k.as_bytes().to_vec();
            kv.push(b'=');
            kv.extend_from_slice(v.as_bytes());
            CString::new(kv).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut envp: Vec<*mut libc::c_char> = env.iter().map(|e| e.as_ptr().cast_mut()).collect();
    envp.push(std::ptr::null_mut());
    let null = c"/dev/null";
    let mut pid: libc::pid_t = 0;
    // SAFETY: attributes and file actions are initialised before use and destroyed after; argv
    // and envp are NUL-terminated and their strings outlive the call. The environment is a copy
    // taken through std::env (under std's environment lock), not the raw environ.
    let r = unsafe {
        let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
        let mut fa: libc::posix_spawn_file_actions_t = std::mem::zeroed();
        if libc::posix_spawnattr_init(&mut attr) != 0 {
            return Err(io::Error::other("spawn attributes"));
        }
        if libc::posix_spawn_file_actions_init(&mut fa) != 0 {
            libc::posix_spawnattr_destroy(&mut attr);
            return Err(io::Error::other("spawn file actions"));
        }
        let mut none: libc::sigset_t = std::mem::zeroed();
        let mut pipe: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        libc::sigemptyset(&mut pipe);
        libc::sigaddset(&mut pipe, libc::SIGPIPE);
        let setup = [
            libc::posix_spawnattr_setflags(
                &mut attr,
                (libc::POSIX_SPAWN_CLOEXEC_DEFAULT
                    | libc::POSIX_SPAWN_SETSIGMASK
                    | libc::POSIX_SPAWN_SETSIGDEF) as libc::c_short,
            ),
            libc::posix_spawnattr_setsigmask(&mut attr, &none),
            libc::posix_spawnattr_setsigdefault(&mut attr, &pipe),
            libc::posix_spawn_file_actions_addopen(&mut fa, 0, null.as_ptr(), libc::O_RDONLY, 0),
            libc::posix_spawn_file_actions_addopen(&mut fa, 1, null.as_ptr(), libc::O_WRONLY, 0),
            libc::posix_spawn_file_actions_addopen(&mut fa, 2, null.as_ptr(), libc::O_WRONLY, 0),
        ];
        let r = if setup.iter().any(|&r| r != 0) {
            Err(io::Error::other("spawn setup"))
        } else {
            match libc::posix_spawn(
                &mut pid,
                prog.as_ptr(),
                &fa,
                &attr,
                argv.as_ptr(),
                envp.as_ptr(),
            ) {
                0 => Ok(()),
                e => Err(io::Error::from_raw_os_error(e)),
            }
        };
        libc::posix_spawn_file_actions_destroy(&mut fa);
        libc::posix_spawnattr_destroy(&mut attr);
        r
    };
    r?;
    let mut st: libc::c_int = 0;
    // SAFETY: waits for the child just spawned; st is a valid out pointer.
    while unsafe { libc::waitpid(pid, &mut st, 0) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(std::process::ExitStatus::from_raw(st))
}

/// The bundle of the sign-in browser `bundle` to launch: among the apps LaunchServices lists for
/// the id, the first under /Applications or /System/Applications, reached through no symlink,
/// whose code signature satisfies the vendor's requirement (signin::pick_app).
#[cfg(target_os = "macos")]
fn browser_app(bundle: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    use vmmate_urlbroker::signin;
    signin::requirement(bundle)?;
    let id = cf::Str::new(bundle)?;
    // SAFETY: a valid CFString; no error wanted. The array follows the Copy rule.
    let apps = unsafe { cf::LSCopyApplicationURLsForBundleIdentifier(id.0, std::ptr::null_mut()) };
    if apps.is_null() {
        return None;
    }
    let mut paths = Vec::new();
    // SAFETY: apps is a valid CFArray of CFURLs this function owns; each element follows the Get
    // rule (owned by the array, read before its release); buf is valid for its length and the
    // result is NUL-terminated on success.
    unsafe {
        for i in 0..cf::CFArrayGetCount(apps) {
            let u = cf::CFArrayGetValueAtIndex(apps, i);
            let mut buf = [0u8; 1024];
            if !u.is_null()
                && cf::CFURLGetFileSystemRepresentation(
                    u,
                    true,
                    buf.as_mut_ptr(),
                    buf.len() as cf::CFIndex,
                )
            {
                let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                paths.push(std::path::PathBuf::from(std::ffi::OsStr::from_bytes(
                    &buf[..n],
                )));
            }
        }
        cf::CFRelease(apps);
    }
    signin::pick_app(bundle, &paths, signin::APP_ROOTS, |p, req| {
        code_satisfies(p.as_os_str().as_bytes(), req)
    })
}

/// Whether the bundle at `path` has a valid code signature (all architectures, strict) that
/// satisfies the requirement `req`.
#[cfg(target_os = "macos")]
fn code_satisfies(path: &[u8], req: &str) -> bool {
    let Some(text) = cf::Str::new(req) else {
        return false;
    };
    // SAFETY: path is valid for its length; the default allocator. The URL follows the Create
    // rule.
    let url = unsafe {
        cf::CFURLCreateFromFileSystemRepresentation(
            std::ptr::null(),
            path.as_ptr(),
            path.len() as cf::CFIndex,
            true,
        )
    };
    if url.is_null() {
        return false;
    }
    let mut code: cf::SecStaticCodeRef = std::ptr::null();
    let mut r: cf::SecRequirementRef = std::ptr::null();
    // SAFETY: a valid CFURL and CFString and out pointers; each object created here is released
    // here once, and only when it was created.
    unsafe {
        let ok = cf::SecRequirementCreateWithString(text.0, cf::CS_DEFAULT, &mut r) == 0
            && !r.is_null()
            && cf::SecStaticCodeCreateWithPath(url, cf::CS_DEFAULT, &mut code) == 0
            && !code.is_null()
            && cf::SecStaticCodeCheckValidity(code, cf::CS_CHECK, r) == 0;
        if !code.is_null() {
            cf::CFRelease(code);
        }
        if !r.is_null() {
            cf::CFRelease(r);
        }
        cf::CFRelease(url);
        ok
    }
}

#[cfg(target_os = "macos")]
impl Mac for MacOs {
    fn open(&self, url: &str) -> std::result::Result<(), String> {
        // SAFETY: url is valid for its length; a null base and the default allocator.
        let u = unsafe {
            cf::CFURLCreateWithBytes(
                std::ptr::null(),
                url.as_ptr(),
                url.len() as isize,
                cf::UTF8,
                std::ptr::null(),
            )
        };
        if u.is_null() {
            return Err("CFURLCreateWithBytes failed".into());
        }
        // SAFETY: u is a valid CFURL; no out URL wanted.
        let st = unsafe { cf::LSOpenCFURLRef(u, std::ptr::null_mut()) };
        // SAFETY: the URL this function created.
        unsafe { cf::CFRelease(u) };
        if st == 0 {
            Ok(())
        } else {
            Err(format!("LSOpenCFURLRef {st}"))
        }
    }

    fn prompt(&self, title: &str, body: &str) -> bool {
        use vmmate_urlbroker::copy;
        let (Some(t), Some(b), Some(open), Some(cancel)) = (
            cf::Str::new(title),
            cf::Str::new(body),
            cf::Str::new(copy::OPEN),
            cf::Str::new(copy::CANCEL),
        ) else {
            return false;
        };
        let mut response: cf::CFOptionFlags = 0;
        // SAFETY: valid CFStrings and an out pointer; null icon, sound and localization.
        let r = unsafe {
            cf::CFUserNotificationDisplayAlert(
                120.0,
                cf::ALERT_CAUTION,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                t.0,
                b.0,
                cancel.0,
                open.0,
                std::ptr::null(),
                &mut response,
            )
        };
        // Cancel is the default button (Return, and a timeout): only a click on Open opens
        // (review 2026-11-05, M1)
        r == 0 && response & cf::RESPONSE_MASK == cf::RESPONSE_ALTERNATE
    }

    fn default_browser(&self) -> Option<String> {
        const PROBE: &str = "https://example.com/";
        // SAFETY: PROBE is valid for its length; a null base and the default allocator.
        let u = unsafe {
            cf::CFURLCreateWithBytes(
                std::ptr::null(),
                PROBE.as_ptr(),
                PROBE.len() as isize,
                cf::UTF8,
                std::ptr::null(),
            )
        };
        if u.is_null() {
            return None;
        }
        // SAFETY: u is a valid CFURL; no error wanted. The result follows the Copy rule.
        let app = unsafe {
            cf::LSCopyDefaultApplicationURLForURL(u, cf::ROLES_ALL, std::ptr::null_mut())
        };
        // SAFETY: the URL this function created.
        unsafe { cf::CFRelease(u) };
        if app.is_null() {
            return None;
        }
        // SAFETY: app is a valid file URL of an application bundle; the bundle follows the
        // Create rule, its identifier the Get rule (owned by the bundle, read before release).
        unsafe {
            let bundle = cf::CFBundleCreate(std::ptr::null(), app);
            cf::CFRelease(app);
            if bundle.is_null() {
                return None;
            }
            let s = cf::CFBundleGetIdentifier(bundle);
            let mut buf = [0u8; 256];
            let ok = !s.is_null()
                && cf::CFStringGetCString(
                    s,
                    buf.as_mut_ptr().cast(),
                    buf.len() as cf::CFIndex,
                    cf::UTF8,
                );
            cf::CFRelease(bundle);
            ok.then(|| {
                let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                String::from_utf8_lossy(&buf[..n]).into_owned()
            })
        }
    }

    fn has_app(&self, bundle: &str) -> bool {
        browser_app(bundle).is_some()
    }

    fn open_with(&self, url: &str, bundle: &str) -> std::result::Result<(), String> {
        // A normalised https URL, which is never read as an option, and the exact bundle path
        // whose vendor signature was just checked: never `open -b`, which
        // takes whatever LaunchServices registered under the id, a guest-planted bundle included.
        if !url.starts_with("https://") {
            return Err("not an https URL".into());
        }
        let app = browser_app(bundle).ok_or("no signed sign-in browser")?;
        // LaunchServices' own opener, run by the broker outside every sandbox (url-broker.md
        // §16); argv only, no shell
        let st = run_quiet(
            c"/usr/bin/open",
            &["-a".as_ref(), app.as_os_str(), url.as_ref()],
        )
        .map_err(|e| format!("open -a: {e}"))?;
        if st.success() {
            Ok(())
        } else {
            Err(format!("open -a: {st}"))
        }
    }

    fn notice(&self, title: &str, body: &str) {
        let (Some(t), Some(b)) = (cf::Str::new(title), cf::Str::new(body)) else {
            return;
        };
        // SAFETY: valid CFStrings; null icon, sound, localization and default button (OK).
        unsafe {
            cf::CFUserNotificationDisplayNotice(
                30.0,
                cf::ALERT_NOTE,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                t.0,
                b.0,
                std::ptr::null(),
            )
        };
    }
}

#[cfg(not(target_os = "macos"))]
impl Mac for MacOs {
    fn open(&self, _url: &str) -> std::result::Result<(), String> {
        Err("no LaunchServices on this system".into())
    }
    fn prompt(&self, _title: &str, _body: &str) -> bool {
        false
    }
    fn notice(&self, _title: &str, _body: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The browser opener's spawn passes on no descriptor of the broker,
    /// so a relay listener caught between its socket() and its close-on-exec (the worst case:
    /// one that never gets close-on-exec) cannot reach `open`. The control shows that a plain
    /// spawn passes this one on and that the child's check sees it.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_browser_opener_inherits_no_descriptor() {
        use std::os::fd::{FromRawFd, OwnedFd};
        // SAFETY: socket has no preconditions.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        // SAFETY: fd was just returned by socket and is owned by nobody else.
        let sock = unsafe { OwnedFd::from_raw_fd(fd) };
        let path = format!("/dev/fd/{}", sock.as_raw_fd());
        #[allow(clippy::disallowed_methods, reason = "the control: a plain spawn")]
        let plain = std::process::Command::new("/bin/test")
            .args(["-e", &path])
            .status()
            .unwrap();
        assert!(
            plain.success(),
            "the control spawn did not see {path}: {plain}"
        );
        let st = run_quiet(c"/bin/test", &["-e".as_ref(), path.as_ref()]).unwrap();
        assert_eq!(st.code(), Some(1), "the opener's child had {path}: {st}");
        drop(sock);
    }

    /// U4: the prepared flip. `=0` is off and `=1` on under either default; unset or any other
    /// value follows the default, which stays off.
    #[test]
    fn the_switch_overrides_the_default() {
        for default_on in [false, true] {
            assert!(!switch_value(Some("0"), default_on));
            assert!(switch_value(Some("1"), default_on));
            assert_eq!(switch_value(None, default_on), default_on);
            assert_eq!(switch_value(Some(""), default_on), default_on);
            assert_eq!(switch_value(Some("yes"), default_on), default_on);
        }
        const { assert!(!DEFAULT_ON) };
    }

    #[test]
    fn the_switch_overrides_the_environments_answer() {
        for wanted in [false, true] {
            let default_on = DEFAULT_ON || wanted;
            assert!(!switch_value(Some("0"), default_on));
            assert!(switch_value(Some("1"), default_on));
            assert_eq!(switch_value(None, default_on), wanted);
            assert_eq!(switch_value(Some(""), default_on), wanted);
            assert_eq!(switch_value(Some("yes"), default_on), wanted);
        }
    }

    #[test]
    fn ensure_lock_is_one_at_a_time() {
        let d = std::env::temp_dir().join(format!("urlbroker-ensure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let first = ensure_lock(&d).unwrap();
        let d2 = d.clone();
        let t = Instant::now();
        let second = std::thread::spawn(move || ensure_lock(&d2).map(|_| t.elapsed()));
        std::thread::sleep(Duration::from_millis(300));
        drop(first);
        let waited = second.join().unwrap().unwrap();
        assert!(waited >= Duration::from_millis(250), "{waited:?}");
        // a lock whose file was removed while it was awaited is not taken: the folder is gone
        let held = ensure_lock(&d).unwrap();
        let d3 = d.clone();
        let third = std::thread::spawn(move || ensure_lock(&d3).is_err());
        std::thread::sleep(Duration::from_millis(100));
        std::fs::remove_dir_all(&d).unwrap();
        drop(held);
        assert!(third.join().unwrap());
    }

    #[test]
    fn options() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let o = parse_opts(&a(&[
            "--server-dir",
            "/s",
            "--wineserver",
            "/e/bin/wineserver",
            "--dir",
            "/d",
            "--env",
            "e1",
            "--launcher",
            "battlenet",
            "--hosts",
            "battle.net,blizzard.com",
        ]))
        .unwrap();
        assert_eq!(o.launcher.map(|l| l.vendor), Some("battlenet"));
        assert_eq!(o.hosts, ["battle.net", "blizzard.com"]);
        assert_eq!(o.wineserver, PathBuf::from("/e/bin/wineserver"));
        assert!(parse_opts(&a(&["--server-dir", "/s", "--dir", "/d"])).is_none());
        // the wineserver to pin the peer to is required
        assert!(parse_opts(&a(&["--server-dir", "/s", "--dir", "/d", "--env", "e1"])).is_none());
        let bad = a(&[
            "--server-dir",
            "/s",
            "--dir",
            "/d",
            "--env",
            "e",
            "--launcher",
            "nope",
        ]);
        assert!(parse_opts(&bad).is_none());
        let bad = a(&[
            "--server-dir",
            "/s",
            "--dir",
            "/d",
            "--env",
            "e",
            "--x",
            "y",
        ]);
        assert!(parse_opts(&bad).is_none());
        assert!(o.test.is_none());
        // LS4: the profile is named by its id (Epic has two)
        let v2 = a(&[
            "--server-dir",
            "/s",
            "--wineserver",
            "/w",
            "--dir",
            "/d",
            "--env",
            "e1",
            "--launcher",
            "epic-v2",
        ]);
        let l = parse_opts(&v2).unwrap().launcher.unwrap();
        assert_eq!((l.id, l.vendor), ("epic-v2", "epic"));
    }

    /// U3: the test profile reaches the broker only as its option, and only in a build that has
    /// it (debug or the vmmate-urlbroker test-profile feature).
    #[test]
    fn test_profile_option() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let base = [
            "--server-dir",
            "/s",
            "--wineserver",
            "/w",
            "--dir",
            "/d",
            "--env",
            "e1",
        ];
        let with = |port: &str| {
            let mut v = a(&base);
            v.extend(a(&[testprofile::ARG, port]));
            parse_opts(&v).unwrap()
        };
        let o = with("47820");
        assert_eq!(
            o.test.map(|t| t.port()),
            testprofile::BUILT.then_some(47820)
        );
        assert!(with("80").test.is_none());
        assert!(with("x").test.is_none());
        assert!(parse_opts(&a(&base)).unwrap().test.is_none());
    }
}
