//! vmmate-pads: the game controller service of one environment.
//!
//!   vmmate-pads --prefix <WINEPREFIX> [--fake N] [--max-secs S] [--server-dir D] [--lock F]
//!
//! Creates `<prefix>/drive_c/windows/vmmate/input/{pads,rumble}.bin` (the pad table,
//! crates/vmmate-padtable; no symlink followed, crates/vmmate-input/src/host.rs) and keeps it
//! current until SIGTERM/SIGINT or `--max-secs` (default 12 h), then removes it. One service per
//! prefix (a second one exits with status 3):
//! - default: GameController.framework controllers (no permission prompt), rumble via CoreHaptics;
//! - `--fake N`: N scripted controllers (0..4) instead, for tests without hardware: the left
//!   stick turns a circle every 2 s, A is held every other second, packets advance at 50 Hz;
//!   `--fake 0` is a live table with no controller.
//!
//! - `--server-dir D`: the environment's wineserver directory; the service stops once its
//!   `socket` is gone (3 checks a second apart after it was seen, 30 if it never came) or the
//!   prefix's drive_c is gone, so it never outlives the environment's session (the controller
//!   starts it with the session: crates/vmmate/src/pads.rs);
//! - `--lock F`: a file (not followed if a link) held with an exclusive flock while the service
//!   runs, holding `<pid>\n<server dir>\n`; another holder means another service: exit 3.
//!
//! The Windows side reads the table only with `VMMATE_INPUT=1` (crates/vmmate-xinput).

#[cfg(target_os = "macos")]
fn main() {
    std::process::exit(mac::main());
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("vmmate-pads: macOS only");
    std::process::exit(2);
}

#[cfg(target_os = "macos")]
mod mac {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use vmmate_input::host::{RenewLimiter, TableFile, now_secs};
    use vmmate_input::{
        F_CONNECTED, F_FFB, Pad, RumbleTracker, SlotWriter, Snapshot, Table, battery, button,
    };

    static STOP: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_signal(_: libc::c_int) {
        STOP.store(true, Ordering::Relaxed);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: *const core::ffi::c_void;
        fn CFRunLoopRunInMode(mode: *const core::ffi::c_void, seconds: f64, once: u8) -> i32;
    }

    fn usage() -> i32 {
        eprintln!(
            "usage: vmmate-pads --prefix <WINEPREFIX> [--fake N] [--max-secs S] [--server-dir D] [--lock F]"
        );
        2
    }

    pub fn main() -> i32 {
        let mut prefix = None;
        let mut fake = None;
        let mut max_secs = 12 * 3600u64;
        let mut server_dir: Option<PathBuf> = None;
        let mut lock: Option<PathBuf> = None;
        let mut it = std::env::args().skip(1);
        while let Some(a) = it.next() {
            let v = it.next();
            match (a.as_str(), v) {
                ("--prefix", Some(v)) => prefix = Some(PathBuf::from(v)),
                ("--fake", Some(v)) => match v.parse::<usize>() {
                    Ok(n) if n <= vmmate_input::SLOTS => fake = Some(n),
                    _ => return usage(),
                },
                ("--max-secs", Some(v)) => match v.parse() {
                    Ok(n) => max_secs = n,
                    Err(_) => return usage(),
                },
                ("--server-dir", Some(v)) => server_dir = Some(PathBuf::from(v)),
                ("--lock", Some(v)) => lock = Some(PathBuf::from(v)),
                _ => return usage(),
            }
        }
        let Some(prefix) = prefix else { return usage() };
        if !prefix.join("drive_c").is_dir() {
            eprintln!("vmmate-pads: {} has no drive_c", prefix.display());
            return 1;
        }
        // held until the process ends (the kernel drops the flock with the descriptor)
        let _lock = match lock.as_deref().map(|l| take_lock(l, server_dir.as_deref())) {
            None => None,
            Some(Ok(f)) => Some(f),
            Some(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                eprintln!("vmmate-pads: another vmmate-pads holds its lock");
                return 3;
            }
            Some(Err(e)) => {
                eprintln!("vmmate-pads: lock: {e}");
                return 1;
            }
        };
        // SAFETY: installing async-signal-safe handlers (one atomic store).
        unsafe {
            libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGHUP, on_signal as *const () as libc::sighandler_t);
        }
        let mut file = match TableFile::create(&prefix) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                eprintln!(
                    "vmmate-pads: another vmmate-pads serves {}",
                    prefix.display()
                );
                return 3;
            }
            Err(e) => {
                eprintln!("vmmate-pads: {}: {e}", prefix.display());
                return 1;
            }
        };
        let t = file.table();
        let mut keeper = Keeper {
            beat: now_secs(),
            limiter: RenewLimiter::default(),
            deferred: false,
        };
        t.init(std::process::id(), keeper.beat);
        println!(
            "vmmate-pads: table {} (pid {})",
            file.path().display(),
            std::process::id()
        );
        let deadline = Instant::now() + Duration::from_secs(max_secs);
        watch_session(prefix.clone(), server_dir);
        let ok = match fake {
            Some(n) => run_fake(&mut file, &mut keeper, n, deadline),
            None => run_gc(&mut file, &mut keeper, deadline),
        };
        println!("vmmate-pads: stopped");
        if ok { 0 } else { 1 }
    }

    /// Take `path`'s exclusive lock without following a link and record who holds it.
    fn take_lock(
        path: &std::path::Path,
        server_dir: Option<&std::path::Path>,
    ) -> std::io::Result<std::fs::File> {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        f.set_len(0)?;
        let dir = server_dir
            .map(|d| d.display().to_string())
            .unwrap_or_default();
        f.write_all(format!("{}\n{dir}\n", std::process::id()).as_bytes())?;
        Ok(f)
    }

    /// Stop the service (STOP) when the session ends: the prefix's drive_c is gone, or (with a
    /// server directory) its wineserver socket is gone 3 checks in a row after it was seen, or
    /// for 30 checks when it never appeared (a launch that failed).
    fn watch_session(prefix: PathBuf, server_dir: Option<PathBuf>) {
        let socket = server_dir.map(|d| d.join("socket"));
        let spawned = std::thread::Builder::new()
            .name("session-watch".into())
            .spawn(move || {
                let (mut seen, mut absent) = (false, 0u32);
                while !STOP.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(1));
                    let gone = if !prefix.join("drive_c").is_dir() {
                        Some("the environment is gone")
                    } else if let Some(s) = &socket {
                        if s.exists() {
                            (seen, absent) = (true, 0);
                        } else {
                            absent += 1;
                        }
                        (absent >= if seen { 3 } else { 30 })
                            .then_some("the environment's wineserver is gone")
                    } else {
                        None
                    };
                    if let Some(why) = gone {
                        println!("vmmate-pads: {why}");
                        STOP.store(true, Ordering::Relaxed);
                    }
                }
            });
        if let Err(e) = spawned {
            eprintln!("vmmate-pads: no session watch: {e}");
        }
    }

    /// The table's upkeep: the last heartbeat written and the renewal rate limit.
    struct Keeper {
        beat: u32,
        limiter: RenewLimiter,
        /// A deferral was logged (once per run of deferrals).
        deferred: bool,
    }

    impl Keeper {
        /// Every half second, on the thread that writes the table: the files checked against
        /// what `w` published (host.rs); a changed file is replaced (rate-limited), then
        /// `republish` writes the pads into the fresh table; then the heartbeat. False: the
        /// files could not be renewed (the service stops).
        fn keep(
            &mut self,
            file: &mut TableFile,
            w: &SlotWriter,
            republish: impl FnOnce(&Table),
        ) -> bool {
            let t = file.table();
            if let Some(why) = file.check(w, self.beat) {
                match self.limiter.allow(Instant::now()) {
                    Ok(()) => {
                        self.deferred = false;
                        eprintln!("vmmate-pads: {why}: replacing the table files");
                        if let Err(e) = file.renew() {
                            eprintln!("vmmate-pads: cannot replace the table files: {e}");
                            return false;
                        }
                        self.beat = now_secs();
                        t.init(std::process::id(), self.beat);
                        republish(&t);
                    }
                    Err(wait) => {
                        if !self.deferred {
                            self.deferred = true;
                            eprintln!(
                                "vmmate-pads: {why}: too many replacements, the next in {} s",
                                wait.as_secs() + 1
                            );
                        }
                    }
                }
            }
            self.beat = now_secs();
            t.heartbeat(self.beat);
            true
        }
    }

    fn run_gc(file: &mut TableFile, keeper: &mut Keeper, deadline: Instant) -> bool {
        let mut s = vmmate_input::gc::Service::new(file.table());
        println!(
            "vmmate-pads: GameController, {} controller(s)",
            s.connected()
        );
        let mut beat = Instant::now();
        while !STOP.load(Ordering::Relaxed) && Instant::now() < deadline {
            // input arrives through the handlers while the loop runs; rumble requests are
            // checked between slices (10 ms with a rumble-capable controller, else 40 ms)
            let slice = if s.any_rumble() { 0.01 } else { 0.04 };
            // SAFETY: the main thread's run loop, default mode.
            unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, slice, 0) };
            s.tick(&file.read_rumble());
            if beat.elapsed() >= Duration::from_millis(500) {
                let w = s.writer();
                if !keeper.keep(file, &w, |_| s.republish()) {
                    return false;
                }
                beat = Instant::now();
            }
        }
        true
    }

    #[allow(
        clippy::needless_range_loop,
        reason = "slot is the table index and the rumble index"
    )]
    fn run_fake(file: &mut TableFile, keeper: &mut Keeper, n: usize, deadline: Instant) -> bool {
        println!("vmmate-pads: {n} fake controller(s)");
        let t = file.table();
        let mut w = SlotWriter::default();
        let start = Instant::now();
        let mut beat = Instant::now();
        let mut rumble = RumbleTracker::default();
        while !STOP.load(Ordering::Relaxed) && Instant::now() < deadline {
            let el = start.elapsed().as_secs_f32();
            let changed = rumble.update(&file.read_rumble(), now_secs());
            for slot in 0..vmmate_input::SLOTS {
                if changed & (1 << slot) != 0 {
                    let (l, r) = rumble.want(slot);
                    println!("vmmate-pads: rumble slot {slot} left {l} right {r}");
                }
            }
            for slot in 0..n {
                let phase = el * std::f32::consts::PI + slot as f32;
                let s = Snapshot {
                    a: (el as u32 + slot as u32) % 2 == 1,
                    left_x: phase.cos(),
                    left_y: phase.sin(),
                    right_trigger: 0.5,
                    ..Snapshot::default()
                };
                w.update(
                    &t,
                    slot,
                    Pad {
                        flags: F_CONNECTED | F_FFB,
                        gamepad: s.gamepad(),
                        vendor: vmmate_input::XBOX360_VID,
                        product: vmmate_input::XBOX360_PID,
                        battery_type: battery::TYPE_WIRED,
                        battery_level: battery::LEVEL_FULL,
                        caps_buttons: button::ALL,
                        ..Pad::default()
                    },
                );
            }
            if beat.elapsed() >= Duration::from_millis(500) {
                if !keeper.keep(file, &w, |t| w.republish(t)) {
                    return false;
                }
                beat = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }
}
