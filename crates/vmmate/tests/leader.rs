//! The freeze leader as shipped (the `vmmate-leader` binary's copy next to the host copy)
//! under the real sandbox (containment Phase 2, docs/designs/containment.md): a confined spawn
//! keeps its pid, stdio and exit status; its instance gets one leader, which a stop finds and
//! asks to freeze, after which no process of the instance can fork; the leader leaves with the
//! instance. The library's unit tests cannot run it: their harness is not VMMate.
//!
//! Bounded: each test starts at most 4 processes (the program, the leader, one short-lived
//! intermediate, one attempted fork) and kills and reaps what it started on every exit path.

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use vmmate::envhost::install_copy;
use vmmate::leader;
use vmmate::policy::{Confined, ConfinedSpawner, ProfileSpec};

struct Fixture {
    root: PathBuf,
    /// the leader copy
    leader: PathBuf,
    env: PathBuf,
    engine: PathBuf,
    server: PathBuf,
    libexec: PathBuf,
    spawner: ConfinedSpawner,
    /// pids this test started (programs and the leaders found), killed on drop if still there
    pids: std::cell::RefCell<Vec<i32>>,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        // Short paths: the server dir may hold Unix sockets (SUN_LEN is 104).
        let root = vmmate::policy::real_path(Path::new("/tmp"))
            .join(format!("vmm-ld-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (env, server, locks, engine) = (
            root.join("env"),
            root.join("server"),
            root.join("locks"),
            root.join("engine"),
        );
        for d in [&env, &server, &locks, &engine] {
            std::fs::create_dir_all(d).unwrap();
        }
        let exe =
            install_copy(&root.join("home"), Path::new(env!("CARGO_BIN_EXE_vmmate"))).unwrap();
        let lead = leader::install(&exe, Path::new(env!("CARGO_BIN_EXE_vmmate-leader"))).unwrap();
        assert_eq!(lead, leader::leader_exe(&exe));
        let spawner = ConfinedSpawner::new(&ProfileSpec {
            engine_root: engine.clone(),
            env_root: env.clone(),
            server_dir: server.clone(),
            lock_dir: locks,
            guest_dir: None,
            frames_dir: None,
            metal_cache: false,
            read_only: vec![],
            exit_log: None,
            host_exe: Some(exe.clone()),
            devices: vec![],
            capture: Default::default(),
            grants: Default::default(),
        })
        .unwrap()
        .with_leader();
        assert!(spawner.has_leader());
        Self {
            leader: lead,
            libexec: exe.parent().unwrap().to_path_buf(),
            root,
            env,
            engine,
            server,
            spawner,
            pids: Default::default(),
        }
    }

    fn sh(&self, script: &str) -> Confined {
        let c = self
            .spawner
            .command(Path::new("/bin/sh"), ["-c", script], &[])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.pids.borrow_mut().push(c.id() as i32);
        c
    }

    /// The instance's leaders, waited for (the leader is an orphan once the intermediate
    /// child is reaped, which P does before it execs the program).
    fn leaders(&self, n: usize) -> Vec<i32> {
        let t = Instant::now();
        loop {
            let l = leader::leaders_in(&self.env, &self.engine, Some(&self.server), &self.libexec);
            if l.len() >= n || t.elapsed() > Duration::from_secs(10) {
                self.pids.borrow_mut().extend(&l);
                return l;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for &p in self.pids.borrow().iter() {
            // only a pid still running one of this test's images (a reused pid is someone else's)
            let ours = vmmate::run::process_exe(p).is_some_and(|e| {
                e.starts_with(&self.libexec) || e == Path::new("/bin/sh") || e.ends_with("sleep")
            });
            if ours {
                // SAFETY: a process this test started (its image checked just above).
                unsafe { libc::kill(p, libc::SIGKILL) };
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn gone_within(pid: i32, limit: Duration) -> bool {
    let t = Instant::now();
    while t.elapsed() < limit {
        // SAFETY: signal 0 only checks that the pid exists.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// The program is the spawned process itself (its pid, its output to EOF, its exit status),
/// confined; the instance has exactly one leader, which leaves when the program is done.
#[test]
fn a_led_spawn_is_the_program_and_its_leader_leaves_with_it() {
    let f = Fixture::new("prog");
    // (`kill` is the shell's builtin: no fork)
    let mut c = f.sh("echo $$; read p; kill -0 $p; echo \"kill $?\"; exit 7");
    let pid = c.id() as i32;
    let mut out = std::io::BufReader::new(c.take_stdout().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert_eq!(
        line.trim(),
        pid.to_string(),
        "the program has the spawn's pid"
    );
    let leaders = f.leaders(1);
    assert_eq!(leaders.len(), 1, "one leader: {leaders:?}");
    let l = leaders[0];
    assert_ne!(l, pid);
    assert_eq!(
        vmmate::run::process_cwd(l).as_deref(),
        Some(Path::new("/")),
        "the leader is not in the environment's directory"
    );
    assert_eq!(vmmate::run::fork_frozen(l), Some(false));
    // the leader is its own small binary, signed with its own identifier, which the profile
    // protects: a process of its instance cannot signal it
    let id = vmmate::policy::file_signing_identifier(&f.leader).expect("the leader is signed");
    assert!(
        f.spawner
            .profile()
            .contains(&format!("(target-signing-identifier \"{id}\")"))
    );
    writeln!(c.take_stdin().unwrap(), "{l}").unwrap();
    // the leader holds none of the program's descriptors: its output ends with it
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    assert!(
        rest.contains("kill 1"),
        "the guest could not signal its leader: {rest:?}"
    );
    assert_eq!(c.wait().unwrap().code(), Some(7), "the program's status");
    assert!(
        gone_within(l, Duration::from_secs(5)),
        "the leader left with its instance"
    );
}

/// A stop's freeze: the leader, asked, freezes its whole instance (the kernel denies the
/// program its next fork, and says so from outside); another instance is untouched.
#[test]
fn a_leader_freezes_its_instance_on_request() {
    let f = Fixture::new("frz");
    let mut a = f.sh("read x; /usr/bin/true && echo forked; read y");
    let mut b = f.sh("read x; exit 0");
    let (ap, bp) = (a.id() as i32, b.id() as i32);
    let leaders = f.leaders(2);
    assert_eq!(leaders.len(), 2, "one leader per instance: {leaders:?}");
    // which leader is a's: the one in a's process group
    // SAFETY: getpgid only reads.
    let a_leader = *leaders
        .iter()
        .find(|&&l| unsafe { libc::getpgid(l) } == ap)
        .expect("a leader in a's group");
    let t0 = Instant::now();
    assert_eq!(leader::request_freeze(&[a_leader]), vec![a_leader]);
    while vmmate::run::fork_frozen(ap) != Some(true) && t0.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(1));
    }
    eprintln!("freeze seen from outside after {:?}", t0.elapsed());
    assert_eq!(vmmate::run::fork_frozen(ap), Some(true), "a's instance");
    assert_eq!(vmmate::run::fork_frozen(bp), Some(false), "b's is not");
    let mut ain = a.take_stdin().unwrap();
    // both lines in one write: the frozen shell exits at its denied fork, right after the first
    // line, so a second write could find the pipe closed (BrokenPipe at load)
    ain.write_all(b"\n\n").unwrap();
    drop(ain);
    let mut out = String::new();
    a.take_stdout().unwrap().read_to_string(&mut out).unwrap();
    let _ = a.wait();
    assert!(
        !out.contains("forked"),
        "the frozen program could not fork: {out:?}"
    );
    drop(b.take_stdin());
    assert!(b.wait().unwrap().success(), "b ran on");
}

/// Measurement (contain2), not a gate: `cargo test -p vmmate --test leader -- --ignored
/// --nocapture`. A confined `/usr/bin/true` spawned and waited for, with and without a leader
/// (alternating, 30 each), and the stop-time lookup of an environment's leaders.
#[test]
#[ignore]
fn measure_leader_costs() {
    let f = Fixture::new("cost");
    let plain = ConfinedSpawner::new(&ProfileSpec {
        engine_root: f.engine.clone(),
        env_root: f.env.clone(),
        server_dir: f.server.clone(),
        lock_dir: f.root.join("locks"),
        guest_dir: None,
        frames_dir: None,
        metal_cache: false,
        read_only: vec![],
        exit_log: None,
        host_exe: None,
        devices: vec![],
        capture: Default::default(),
        grants: Default::default(),
    })
    .unwrap();
    let time = |s: &ConfinedSpawner| {
        let t = Instant::now();
        let st = s
            .command(Path::new("/usr/bin/true"), Vec::<&str>::new(), &[])
            .spawn()
            .unwrap()
            .wait()
            .unwrap();
        assert!(st.success());
        t.elapsed().as_secs_f64() * 1000.0
    };
    let (mut a, mut b) = (Vec::new(), Vec::new());
    for _ in 0..30 {
        a.push(time(&plain));
        b.push(time(&f.spawner));
    }
    let med = |v: &mut Vec<f64>| {
        v.sort_by(|x, y| x.partial_cmp(y).unwrap());
        v[v.len() / 2]
    };
    eprintln!(
        "spawn+wait median: plain {:.2} ms, with leader {:.2} ms",
        med(&mut a),
        med(&mut b)
    );
    let mut c = f.sh("read a");
    let l = f.leaders(1);
    eprintln!(
        "leader rss {} KiB",
        vmmate::run::process_rss(l[0]).unwrap_or(0) >> 10
    );
    let mut lt = Vec::new();
    for _ in 0..10 {
        let t = Instant::now();
        let l = leader::leaders_in(&f.env, &f.engine, Some(&f.server), &f.libexec);
        lt.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(l.len(), 1);
    }
    eprintln!("leaders_in median {:.2} ms", med(&mut lt));
    drop(c.take_stdin());
    let _ = c.wait();
}
