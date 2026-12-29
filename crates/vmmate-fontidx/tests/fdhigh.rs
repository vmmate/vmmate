//! High descriptor limit: starting the helper does not walk every descriptor up to a 1M soft
//! `RLIMIT_NOFILE`, and still leaks neither the environment nor a high-numbered descriptor
//! without close-on-exec. A test binary of its own, because it raises this process's descriptor
//! limit.

use std::path::{Path, PathBuf};

use vmmate_fontidx::helper;

fn raise_limit() -> libc::rlim_t {
    const TARGET: libc::rlim_t = 1_048_575;
    // SAFETY: rlimit is a plain struct, read then written for this process.
    unsafe {
        let mut lim: libc::rlimit = std::mem::zeroed();
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim), 0);
        lim.rlim_cur = lim.rlim_max.min(TARGET);
        assert_eq!(
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim),
            0,
            "setrlimit(RLIMIT_NOFILE, {}): {}",
            lim.rlim_cur,
            std::io::Error::last_os_error()
        );
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim), 0);
        lim.rlim_cur
    }
}

fn wait_until_it_starts(helper: &Path) {
    // a child another test thread forks while the copy is open for writing holds that
    // descriptor until it execs, and the copy cannot start meanwhile (ETXTBSY): wait for it
    let t = std::time::Instant::now();
    while !matches!(helper::probe(helper), helper::Probe::Ready(_)) {
        assert!(
            t.elapsed() < std::time::Duration::from_secs(10),
            "the fake helper does not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn spawn_under_a_high_descriptor_limit() {
    let limit = raise_limit();
    #[cfg(not(target_os = "macos"))]
    let _ = limit;

    let dir = std::env::temp_dir().join(format!("vmmate-fontidx-fdhigh-{}", std::process::id()));
    let root = TempDir(dir);
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();

    let helper = root.0.join("vmmate-fontmetrics");
    std::fs::copy(env!("CARGO_BIN_EXE_vmmate-fake-fontmetrics"), &helper).unwrap();
    wait_until_it_starts(&helper);

    // (1) macOS only: helper::probe does not walk 3..limit in the forked child
    #[cfg(target_os = "macos")]
    {
        assert!(
            limit >= 1_000_000,
            "soft RLIMIT_NOFILE is {limit}, expected at least 1_000_000"
        );
        let max_fd = limit as libc::c_int;
        let t = std::time::Instant::now();
        for fd in 3..max_fd {
            // SAFETY: F_GETFD only inspects fd; EBADF on closed descriptors is ignored.
            let _ = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        }
        let walk = t.elapsed();
        let mut fastest = std::time::Duration::MAX;
        for _ in 0..10 {
            let t = std::time::Instant::now();
            assert!(matches!(helper::probe(&helper), helper::Probe::Ready(_)));
            fastest = fastest.min(t.elapsed());
        }
        assert!(
            fastest < walk / 2,
            "fastest probe ({fastest:?}) >= half of fcntl walk ({walk:?}) over 3..{max_fd}"
        );
    }

    // (2) high-numbered descriptor without close-on-exec is not inherited by the helper
    const HIGH_FD: libc::c_int = 50_000;
    const FALLBACK_FD: libc::c_int = 200;
    // SAFETY: duplicating standard input without close-on-exec; closed below.
    let fd = unsafe { libc::fcntl(0, libc::F_DUPFD, HIGH_FD) };
    let (fd, min_fd) = if fd >= 0 {
        (fd, HIGH_FD)
    } else {
        let err = std::io::Error::last_os_error();
        assert!(
            matches!(err.raw_os_error(), Some(libc::EINVAL | libc::EMFILE)),
            "unexpected errno from F_DUPFD {HIGH_FD}: {err}"
        );
        // SAFETY: duplicating standard input without close-on-exec; closed below.
        let fd = unsafe { libc::fcntl(0, libc::F_DUPFD, FALLBACK_FD) };
        (fd, FALLBACK_FD)
    };
    assert!(fd >= min_fd, "F_DUPFD returned {fd}, expected >= {min_fd}");

    let batch = helper::run(&helper, &[b"/a.ttf"]);
    // SAFETY: fd is ours.
    unsafe { libc::close(fd) };
    assert!(batch.started);
    assert!(!batch.degraded, "batch was degraded: {}", batch.stderr);

    let line = std::fs::read_to_string(root.0.join("inherited.log")).unwrap();
    let line: String = line.lines().collect();
    let (env, fds) = line.split_once(' ').unwrap();
    assert_eq!(env, "env=0");
    let fds: Vec<u32> = fds
        .trim_start_matches("fds=")
        .split(',')
        .map(|s| s.parse().unwrap())
        .collect();
    // standard streams and the descriptor the fake lists /dev/fd with
    assert!(fds.len() >= 3, "{fds:?}");
    assert!(fds.iter().all(|&f| f <= 3), "{fds:?}");
}
