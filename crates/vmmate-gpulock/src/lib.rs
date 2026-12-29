//! Test support shared by every crate whose tests open Metal, IOSurface, OpenGL or
//! VideoToolbox clients (vmmate-gpu, vmmate-metal, vmmate-d3d9, vmmate-display,
//! vmmate-media): such a test runs only while its process holds the host's gpu-tests lock
//! (`scripts/with-lock.sh gpu-tests`, check.sh's `gpu_gate`); run without it, it skips with a
//! message instead of touching the GPU. GPU tests run outside the lock wedged the host GPU
//! (2026-10-17, 2026-10-18).
//!
//! The lock protocol is `scripts/lock-lib.sh`: the lock is the directory
//! `~/.vmmate/locks/gpu-tests` holding a random `token`, and the wrapper exports that token
//! to its command as `VMMATE_LOCK_GPU_TESTS`. A test holds the lock when the exported token
//! is the lock directory's current one and the host is not marked GPU-blocked
//! (`~/.vmmate/locks/gpu-blocked`: a hung GPU test, until a reboot). A token that is set but
//! stale (a broken wrapper) fails the test rather than letting a gate pass with no GPU
//! coverage.
//!
//! The guard never takes or queues for the lock itself: its wrapper does, so the queue's
//! priority class (`LK_PRIORITY=1`, exported by `scripts/check.sh` for the merge gate; see
//! lock-lib.sh) applies to the wrapper's take and needs nothing here.
//!
//! Once the guard lets a test run, it holds the device for the rest of the test ([`DeviceHold`]):
//! a process-wide mutex and an `flock` on `<target dir>/gpu-device.lock`, so two GPU tests never
//! run at once, neither on two test threads (`cargo test` without `--test-threads=1`: twelve
//! stream-output tests on twelve threads wedged the GPU driver, 2026-11-13) nor in two test
//! binaries of one target directory. Both waits are bounded ([`DEVICE_WAIT_VAR`], 900 s, and
//! `LK_DEADLINE`): a peer wedged on the GPU cannot exit, so a test that waits
//! past the bound fails naming the holder.
//!
//! Use it as the first statement of the test, before anything that may open a GPU client:
//! `vmmate_gpulock::gpu_test_guard!();` (or `gpu_test_guard!(Ok(()))` in a test returning
//! a `Result`).

use std::path::{Path, PathBuf};

/// The variable `with-lock.sh gpu-tests` exports (lock-lib.sh `lk_var`).
pub const TOKEN_VAR: &str = "VMMATE_LOCK_GPU_TESTS";

/// Set to its own pid by a GPU test that reruns its binary in a child and waits for it
/// (vmmate-gpu's `passes_metal_validation`): a child whose parent has that pid skips the
/// target-dir lock, which its parent holds for it.
pub const HELD_BY_VAR: &str = "VMMATE_GPU_DEVICE_HELD_BY";

/// How many seconds a GPU test waits for the device before it fails (default 900, check.sh's GPU
/// gate deadline); `LK_DEADLINE` (absolute unix seconds, scripts/lock-lib.sh) ends it earlier.
pub const DEVICE_WAIT_VAR: &str = "VMMATE_GPU_DEVICE_WAIT_S";

fn locks_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| Path::new(&h).join(".vmmate/locks"))
}

/// Whether the exported token is the lock's current token and the GPU is not blocked.
pub fn held_with(env_token: Option<&str>, lock_token: Option<&str>, blocked: bool) -> bool {
    match (env_token.map(str::trim), lock_token.map(str::trim)) {
        (Some(e), Some(l)) => !blocked && !e.is_empty() && e == l,
        _ => false,
    }
}

/// [`held_with`] for this process; prints why `test` is skipped when not, and panics when
/// a wrapper exported a token that is not the lock's (a broken gate).
pub fn held(test: &str) -> bool {
    let env = std::env::var(TOKEN_VAR).ok();
    let dir = locks_dir();
    let lock = dir
        .as_ref()
        .and_then(|d| std::fs::read_to_string(d.join("gpu-tests/token")).ok());
    let blocked = dir.as_ref().is_some_and(|d| d.join("gpu-blocked").exists());
    if held_with(env.as_deref(), lock.as_deref(), blocked) {
        return true;
    }
    if !blocked && env.as_deref().is_some_and(|e| !e.trim().is_empty()) {
        panic!("{test}: {TOKEN_VAR} is set but is not the gpu-tests lock's current token");
    }
    eprintln!(
        "{test}: skipped: GPU tests run only under the host GPU lock \
         (scripts/with-lock.sh gpu-tests ..., which exports {TOKEN_VAR}){}",
        if blocked {
            "; the host is GPU-blocked until a reboot"
        } else {
            ""
        }
    );
    false
}

/// A GPU test's hold on the device, from [`enter`] to the end of the test: the process-wide
/// mutex and, unless a parent process holds it for this one ([`HELD_BY_VAR`]), an exclusive
/// `flock` on `gpu-device.lock` in the test binary's target directory (released by the kernel
/// if the process dies). A nested hold on the same thread takes nothing.
pub struct DeviceHold {
    file: Option<std::fs::File>,
    process: Option<std::sync::MutexGuard<'static, ()>>,
}

static DEVICE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The test holding [`DEVICE`], for a waiter's failure message (empty when none does).
static HOLDER: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

thread_local! {
    static DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// [`held`], then the device for this test ([`DeviceHold`]); None: skip the test.
pub fn enter(test: &str) -> Option<DeviceHold> {
    held(test).then(|| hold(test, None))
}

/// The device for `test`, the cross-binary lock at `lock` (None: `gpu-device.lock` in the target
/// directory). Fails closed: panics when the device is not free by the deadline
/// ([`DEVICE_WAIT_VAR`]) or when the lock file cannot be found, opened or locked.
fn hold(test: &str, lock: Option<&Path>) -> DeviceHold {
    let depth = DEPTH.get();
    if depth > 0 {
        DEPTH.set(depth + 1);
        return DeviceHold {
            file: None,
            process: None,
        };
    }
    let (end, secs) = deadline();
    let process = poll_until(end, || match DEVICE.try_lock() {
        Ok(g) => Some(g),
        Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    })
    .unwrap_or_else(|| {
        let holder = HOLDER.lock().map(|h| h.clone()).unwrap_or_default();
        panic!(
            "{test}: the GPU device is still held after {secs} s by test {holder} in this process"
        )
    });
    if let Ok(mut h) = HOLDER.lock() {
        test.clone_into(&mut h);
    }
    let file = if parent_holds() {
        None
    } else {
        let path = lock.map_or_else(|| device_path(test), Path::to_path_buf);
        Some(device_file(test, &path, end, secs))
    };
    DEPTH.set(1);
    DeviceHold {
        file,
        process: Some(process),
    }
}

impl Drop for DeviceHold {
    fn drop(&mut self) {
        DEPTH.set(DEPTH.get().saturating_sub(1));
        if self.process.is_none() {
            return;
        }
        // before the locks go: a waiter never reads this test as the next holder
        if let Some(f) = &self.file {
            let _ = f.set_len(0);
        }
        if let Ok(mut h) = HOLDER.lock() {
            h.clear();
        }
    }
}

/// When a device wait ends: now + [`DEVICE_WAIT_VAR`] seconds (default 900), or `LK_DEADLINE` if
/// earlier; and the seconds that gives, for messages.
fn deadline() -> (std::time::Instant, u64) {
    let mut secs = std::env::var(DEVICE_WAIT_VAR)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(900u64);
    if let Some(at) = std::env::var("LK_DEADLINE")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        secs = secs.min(at.saturating_sub(now));
    }
    (
        std::time::Instant::now() + std::time::Duration::from_secs(secs),
        secs,
    )
}

/// `take` every 20 ms until it answers or `end` passes (one try even past it).
fn poll_until<T>(end: std::time::Instant, mut take: impl FnMut() -> Option<T>) -> Option<T> {
    loop {
        if let Some(t) = take() {
            return Some(t);
        }
        if std::time::Instant::now() >= end {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn parent_holds() -> bool {
    std::env::var(HELD_BY_VAR)
        .is_ok_and(|p| p.trim() == std::os::unix::process::parent_id().to_string())
}

#[cfg(not(unix))]
fn parent_holds() -> bool {
    false
}

/// `gpu-device.lock` in this test binary's target directory; panics when there is none.
fn device_path(test: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|e| {
        panic!("{test}: the GPU device lock: no path to this test binary: {e}")
    });
    let dir = target_dir(&exe, |d| d.join("CACHEDIR.TAG").is_file()).unwrap_or_else(|| {
        panic!(
            "{test}: the GPU device lock: no target directory above {}",
            exe.display()
        )
    });
    dir.join("gpu-device.lock")
}

/// `O_NOFOLLOW`: a link planted at the lock's path is refused, not followed (and its target
/// truncated).
#[cfg(target_os = "macos")]
const O_NOFOLLOW: i32 = 0x0100;
#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const O_NOFOLLOW: i32 = 0o100_000;
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "aarch64", target_arch = "arm"))
))]
const O_NOFOLLOW: i32 = 0o400_000;

/// The lock file `path`, opened without following a link and locked exclusively by the deadline
/// `end`, its holder's pid and test written into it. Fails closed: panics, naming the path and the
/// OS error, when it cannot be opened or locked, and naming the holder when it is still held at
/// `end` (a test wedged on the GPU cannot exit).
fn device_file(test: &str, path: &Path, end: std::time::Instant, secs: u64) -> std::fs::File {
    use std::io::Write;
    let mut open = std::fs::OpenOptions::new();
    open.create(true).truncate(false).read(true).write(true);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, O_NOFOLLOW);
    let mut file = open.open(path).unwrap_or_else(|e| {
        panic!(
            "{test}: the GPU device lock {}: cannot open: {e}",
            path.display()
        )
    });
    let locked = poll_until(end, || match file.try_lock() {
        Ok(()) => Some(Ok(())),
        Err(std::fs::TryLockError::WouldBlock) => None,
        Err(std::fs::TryLockError::Error(e)) => Some(Err(e)),
    });
    match locked {
        Some(Ok(())) => {}
        Some(Err(e)) => panic!(
            "{test}: the GPU device lock {}: cannot lock: {e}",
            path.display()
        ),
        None => {
            let holder = std::fs::read_to_string(path).unwrap_or_default();
            let holder = holder.trim();
            panic!(
                "{test}: the GPU device lock {} is still held after {secs} s by {}; a test wedged \
                 on the GPU cannot exit",
                path.display(),
                if holder.is_empty() {
                    "an unknown process"
                } else {
                    holder
                }
            );
        }
    }
    let _ = file.set_len(0);
    let _ = write!(file, "pid {} test {test}", std::process::id());
    file
}

/// The cargo target directory of the test binary `exe`: its nearest ancestor that `is_target`
/// (holds cargo's `CACHEDIR.TAG`), else the directory above the profile directory
/// (`<target>/<profile>/deps/exe`), skipping a target triple (`<target>/<triple>/<profile>/deps`),
/// so host and cross-target binaries of one target directory share one lock file.
fn target_dir(exe: &Path, is_target: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    if let Some(d) = exe.ancestors().skip(1).find(|d| is_target(d)) {
        return Some(d.to_path_buf());
    }
    let above = exe.parent()?.parent()?.parent()?;
    let triple = above
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.matches('-').count() >= 2);
    Some(if triple { above.parent()? } else { above }.to_path_buf())
}

/// Returns from the calling test (with the given value, if any) unless the gpu-tests lock is
/// held ([`held`]); otherwise holds the device until the test ends ([`enter`]).
#[macro_export]
macro_rules! gpu_test_guard {
    () => {
        let Some(_gpu_device) = $crate::enter(
            ::std::thread::current()
                .name()
                .unwrap_or(::core::module_path!()),
        ) else {
            return;
        };
    };
    ($ret:expr) => {
        let Some(_gpu_device) = $crate::enter(
            ::std::thread::current()
                .name()
                .unwrap_or(::core::module_path!()),
        ) else {
            return $ret;
        };
    };
}

#[cfg(test)]
mod tests {
    use super::held_with;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// A lock file of the test's own in a fresh temporary directory: these tests never wait on or
    /// delay the GPU tests' `gpu-device.lock`.
    fn own_lock(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmmate-gpulock-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join("gpu-device.lock")
    }

    /// A nested hold on one thread takes nothing (no self-deadlock); another thread waits until
    /// the outer hold ends.
    #[test]
    fn one_gpu_test_holds_the_device_at_a_time() {
        let lock = own_lock("threads");
        let outer = super::hold("outer", Some(&lock));
        let inner = super::hold("inner", Some(&lock));
        drop(inner);
        let (tx, rx) = std::sync::mpsc::channel();
        let theirs = lock.clone();
        let other = std::thread::spawn(move || {
            let _h = super::hold("other", Some(&theirs));
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the other thread waits while this one holds the device"
        );
        drop(outer);
        rx.recv_timeout(Duration::from_secs(30))
            .expect("the other thread takes the device once it is released");
        other.join().unwrap();
    }

    #[test]
    fn the_device_lock_lives_in_the_target_dir() {
        let exe = Path::new("/w/target/aarch64-apple-darwin/debug/deps/vmmate_gpu-0123");
        assert_eq!(
            super::target_dir(exe, |d| d == Path::new("/w/target")),
            Some(PathBuf::from("/w/target"))
        );
        assert_eq!(
            super::target_dir(exe, |_| false),
            Some(PathBuf::from("/w/target")),
            "no CACHEDIR.TAG: above the profile and the triple"
        );
        assert_eq!(
            super::target_dir(Path::new("/w/target/debug/deps/vmmate_gpu-0123"), |_| {
                false
            }),
            Some(PathBuf::from("/w/target")),
            "a host binary: the same directory"
        );
    }

    /// The child half of [`a_peer_binary_waits_for_the_device_file_unless_its_parent_holds_it`].
    #[test]
    #[ignore = "run in a child process by a_peer_binary_waits_for_the_device_file_unless_its_parent_holds_it"]
    fn child_takes_the_device() {
        let Some(lock) = std::env::var_os("VMMATE_GPULOCK_CHILD") else {
            return;
        };
        let _h = super::hold("child_takes_the_device", Some(Path::new(&lock)));
        println!("child took the device");
    }

    /// Another test binary waits for the target-dir lock and fails past its deadline naming the
    /// holder; a child whose parent holds the device ([`super::HELD_BY_VAR`], the Metal
    /// validation rerun) does not wait. No GPU is touched.
    #[test]
    fn a_peer_binary_waits_for_the_device_file_unless_its_parent_holds_it() {
        let lock = own_lock("peer");
        let h = super::hold("parent", Some(&lock));
        let child = |held_by: Option<u32>| {
            let mut c = std::process::Command::new(std::env::current_exe().unwrap());
            c.args([
                "tests::child_takes_the_device",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("VMMATE_GPULOCK_CHILD", &lock)
            .env(super::DEVICE_WAIT_VAR, "1")
            .env_remove(super::HELD_BY_VAR)
            .env_remove("LK_DEADLINE");
            if let Some(p) = held_by {
                c.env(super::HELD_BY_VAR, p.to_string());
            }
            let out = c.output().unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            (out.status.success(), text)
        };
        let (ok, text) = child(None);
        assert!(
            !ok && text.contains("still held after 1 s by pid ")
                && text.contains(&format!("pid {} test parent", std::process::id())),
            "a peer binary fails past its deadline, naming the holder:
{text}"
        );
        let (ok, text) = child(Some(std::process::id()));
        assert!(
            ok && text.contains("child took the device"),
            "the parent's child does not wait:
{text}"
        );
        drop(h);
        assert_eq!(
            std::fs::read_to_string(&lock).unwrap(),
            "",
            "a released lock names no holder"
        );
        let (ok, text) = child(None);
        assert!(
            ok,
            "a peer takes the released lock:
{text}"
        );
    }

    /// The lock fails closed: a link planted at its path is refused (its target is not truncated)
    /// and a path that cannot be opened fails the test, naming the path.
    #[cfg(unix)]
    #[test]
    fn the_device_lock_fails_closed() {
        let lock = own_lock("closed");
        let victim = lock.with_file_name("victim");
        std::fs::write(&victim, "keep").unwrap();
        let _ = std::fs::remove_file(&lock);
        std::os::unix::fs::symlink(&victim, &lock).unwrap();
        let end = std::time::Instant::now();
        let r = std::panic::catch_unwind(|| super::device_file("t", &lock, end, 0));
        assert!(r.is_err(), "a planted link is refused");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        let missing = lock.with_file_name("no-such-dir").join("gpu-device.lock");
        let r = std::panic::catch_unwind(|| super::device_file("t", &missing, end, 0));
        let msg = r.unwrap_err();
        let msg = msg.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(
            msg.contains("cannot open") && msg.contains("no-such-dir"),
            "{msg}"
        );
    }

    #[test]
    fn the_lock_is_held_only_with_the_current_token_and_no_block() {
        assert!(held_with(Some("ab12"), Some("ab12\n"), false));
        assert!(
            !held_with(Some("ab12"), Some("cd34\n"), false),
            "a stale token"
        );
        assert!(!held_with(None, Some("ab12"), false), "no wrapper");
        assert!(!held_with(Some("ab12"), None, false), "no lock directory");
        assert!(!held_with(Some(""), Some(""), false), "empty tokens");
        assert!(
            !held_with(Some("ab12"), Some("ab12"), true),
            "GPU-blocked host"
        );
    }

    #[test]
    fn the_guard_returns_its_value_without_the_lock() {
        fn guarded() -> Result<u32, ()> {
            crate::gpu_test_guard!(Ok(0));
            Ok(1)
        }
        // run without the lock (no token exported): the guard returns early
        if std::env::var(super::TOKEN_VAR).is_err() {
            assert_eq!(guarded(), Ok(0));
        }
    }
}
