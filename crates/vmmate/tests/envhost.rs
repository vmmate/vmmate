//! The environment host as shipped (the VMMate binary in `__env-host` mode) under the
//! real sandbox: what it starts is confined like any engine process, stays in the host's
//! sandbox instance (signals between them are allowed, to anything else they are not),
//! and its exits are reported. The library's unit tests cannot run it: their harness is
//! not VMMate.

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use vmmate::envhost::{EnvHost, HostCmd, install_copy};
use vmmate::policy::{ConfinedSpawner, ProfileSpec};

fn sh(spawner: &ConfinedSpawner, env_dir: &Path, script: &str) -> HostCmd {
    HostCmd {
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), script.into()],
        env: spawner.child_env(&[]),
        cwd: env_dir.to_path_buf(),
    }
}

#[test]
fn hosted_processes_are_confined_and_share_the_hosts_sandbox_instance() {
    // Short paths: the server dir holds Unix sockets (SUN_LEN is 104).
    // Canonical: /tmp is a link, and the hosted spawn opens its working directory without
    // following one (envhost cwd_fd).
    let root = PathBuf::from(format!("/tmp/vmm-eh-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let (env, server, locks, engine) = (
        root.join("env"),
        root.join("server"),
        root.join("locks"),
        root.join("engine"),
    );
    for d in [&env, &server, &locks, &engine] {
        std::fs::create_dir_all(d).unwrap();
    }
    let outside = root.join("outside.txt");
    std::fs::write(&outside, b"secret").unwrap();
    let exe = install_copy(&root.join("home"), Path::new(env!("CARGO_BIN_EXE_vmmate"))).unwrap();
    let spawner = ConfinedSpawner::new(&ProfileSpec {
        engine_root: engine,
        env_root: env.clone(),
        server_dir: server,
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
    .unwrap();
    let host = EnvHost::start(&spawner, &exe, env.clone()).unwrap();
    let null = std::fs::File::open("/dev/null").unwrap();
    let log = std::fs::File::create(env.join("log")).unwrap();
    let fds = [null.as_raw_fd(), log.as_raw_fd(), log.as_raw_fd()];
    let run = |script: &str| {
        let c = host.spawn(&sh(&spawner, &env, script), fds).unwrap();
        c.wait_timeout(Duration::from_secs(20))
            .expect("exit reported")
            .code()
    };

    // The environment is writable and the exit code comes back.
    assert_eq!(run("echo inside > out; exit 3"), Some(3));
    assert_eq!(
        std::fs::read_to_string(env.join("out")).unwrap(),
        "inside\n"
    );
    // Outside the environment nothing is readable: the child is confined.
    assert_ne!(run(&format!("cat {}", outside.display())), Some(0));
    // Same sandbox instance: the host (its parent) can be signalled, unless its profile protects
    // its signing identifier (a development build's re-signed copy, TP1: guests never signal
    // their host); this test process, outside the sandbox, cannot.
    let host_signalled = run(&format!("kill -0 {}", host.pid()));
    if host.protected() {
        assert_ne!(host_signalled, Some(0));
        // the instance itself is shared: a sibling started by the same host is reachable
        assert_eq!(run("sleep 5 & kill -0 $!; r=$?; kill $!; exit $r"), Some(0));
    } else {
        assert_eq!(host_signalled, Some(0));
    }
    assert_ne!(run(&format!("kill -0 {}", std::process::id())), Some(0));

    // Descriptor 3 (a `run` program's stderr): only when asked for, and
    // then exactly the descriptor given, through the host and through a direct confined spawn.
    assert_ne!(
        run("echo leaked >&3"),
        Some(0),
        "fd 3 must not reach a child by default"
    );
    let three = std::fs::File::create(env.join("three")).unwrap();
    let c = host
        .spawn_with_fd3(
            &sh(&spawner, &env, "echo hosted >&3"),
            fds,
            Some(three.as_raw_fd()),
        )
        .unwrap();
    let st = c
        .wait_timeout(Duration::from_secs(20))
        .expect("exit reported");
    assert_eq!(st.code(), Some(0));
    {
        use std::os::fd::AsFd;
        let mut direct = spawner.command_with_fd3(
            Path::new("/bin/sh"),
            ["-c", "echo direct >&3; echo no-four >&4"],
            &[],
            Some(three.as_fd()),
        );
        let st = direct.status().unwrap();
        // fd 3 written; fd 4 (or anything else of this test process) is not there
        assert_eq!(st.code(), Some(1) /* the >&4 redirection fails */);
    }
    assert_eq!(
        std::fs::read_to_string(env.join("three")).unwrap(),
        "hosted\ndirect\n"
    );

    // XVF1: a host on the startup disk is its own TCC subject, so a hosted spawn given
    // a path on a data root is refused before the request is sent, as a direct confined spawn is
    // (temp root added for this thread only); a path elsewhere still runs.
    let x9 = root.join("x9");
    std::fs::create_dir_all(&x9).unwrap();
    vmmate::policy::guard_extra_roots(vec![("x9".into(), x9.clone())]);
    let marker = root.join("hosted-ran");
    let mut on_root = sh(&spawner, &env, &format!("touch {}", marker.display()));
    on_root.args.push(x9.join("f").into());
    let e = host.spawn(&on_root, fds).err().expect("refused");
    assert!(e.to_string().contains("data root x9"), "{e}");
    let direct = spawner
        .command(
            Path::new("/bin/sh"),
            ["-c", "exit 0", x9.to_str().unwrap()],
            &[],
        )
        .status()
        .unwrap_err();
    assert_eq!(direct.raw_os_error(), Some(libc::ENOTSUP), "{direct}");
    assert_eq!(run("exit 0"), Some(0));
    vmmate::policy::guard_extra_roots(vec![]);
    assert!(!marker.exists());

    // A child that outlives a killed host: its status is gone, so it counts as killed
    // once it no longer exists.
    let long = host
        .spawn(&sh(&spawner, &env, "exec sleep 30"), fds)
        .unwrap();
    assert!(host.alive());
    host.kill();
    assert!(!host.alive());
    // SAFETY: SIGKILL to the sleep we started (its pid was checked to be the host's child).
    unsafe { libc::kill(long.id() as i32, libc::SIGKILL) };
    let st = long
        .wait_timeout(Duration::from_secs(10))
        .expect("counted as exited");
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&st),
        Some(libc::SIGKILL)
    );
    let _ = std::fs::remove_dir_all(&root);
}
