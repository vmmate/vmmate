//! The helper's command line and request handling (docs/specs/font-metrics-helper.md sections 2
//! and 3), run as the controller runs it: a separate process with an empty environment.

use std::io::Write;
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_vmmate-fontmetrics");

fn run(args: &[&str], input: &[u8]) -> (i32, Vec<u8>) {
    let mut child = Command::new(BIN)
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    (out.status.code().unwrap_or(-1), out.stdout)
}

fn request(path: &[u8]) -> Vec<u8> {
    let mut r = (path.len() as u32).to_le_bytes().to_vec();
    r.extend_from_slice(path);
    r
}

const IN_PROCESS: &[u8] = b"MFM1\0\0\0\0\0\0\0\0";

#[test]
fn version_and_arguments() {
    let (code, out) = run(&["--version"], b"");
    assert_eq!(code, 0);
    let line = String::from_utf8(out).unwrap();
    let words: Vec<&str> = line.trim_end_matches('\n').split(' ').collect();
    assert_eq!(words.len(), 3, "{line}");
    assert_eq!((words[0], words[1]), ("vmmate-fontmetrics", "1"));
    assert!(words[2].parse::<u32>().is_ok());
    assert!(line.ends_with('\n') && line.lines().count() == 1);
    for args in [
        &[][..],
        &["--batch"],
        &["--batch", "2"],
        &["--batch", "01"],
        &["--batch", "1", "x"],
        &["--version", "x"],
        &["-h"],
        &["--batch=1"],
    ] {
        let (code, out) = run(args, &request(b"/nonexistent"));
        assert_eq!((code, out.len()), (2, 0), "{args:?}");
    }
}

#[test]
fn requests_that_end_the_batch() {
    let one = request(b"/nonexistent/a.ttf");
    let bad: Vec<(&str, Vec<u8>)> = vec![
        ("length 0", 0u32.to_le_bytes().to_vec()),
        (
            "length 4097",
            [&4097u32.to_le_bytes()[..], &[b'/'; 4097][..]].concat(),
        ),
        ("relative", request(b"fonts/a.ttf")),
        ("not UTF-8", request(b"/a\xff.ttf")),
        ("NUL", request(b"/a\0b.ttf")),
        ("truncated length", vec![5, 0]),
        (
            "truncated path",
            [&9u32.to_le_bytes()[..], b"/abc"].concat(),
        ),
    ];
    for (what, r) in bad {
        // first alone, then after a good request that is still answered
        let (code, out) = run(&["--batch", "1"], &r);
        assert_eq!((code, out.as_slice()), (3, &b""[..]), "{what}");
        let (code, out) = run(&["--batch", "1"], &[one.clone(), r, one.clone()].concat());
        assert_eq!(
            (code, out.as_slice()),
            (3, IN_PROCESS),
            "{what} after a request"
        );
    }
    // the longest path is accepted
    let (code, out) = run(&["--batch", "1"], &request(&[b'/'; 4096]));
    assert_eq!((code, out.as_slice()), (0, IN_PROCESS));
}

#[test]
fn a_batch_answers_in_order() {
    let (code, out) = run(&["--batch", "1"], b"");
    assert_eq!((code, out.len()), (0, 0));
    let dir = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("vmmate-fontmetrics-proto-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let empty = dir.join("empty.ttf");
    std::fs::write(&empty, b"").unwrap();
    let mut input = Vec::new();
    let mut n = 0;
    for p in ["/nonexistent", empty.to_str().unwrap()] {
        input.extend(request(p.as_bytes()));
        n += 1;
    }
    // the distribution's Wine data fonts, when installed, between the two
    let wine = std::path::Path::new("/usr/share/wine/fonts/vgasys.fon");
    if wine.is_file() {
        input.extend(request(wine.to_str().unwrap().as_bytes()));
        n += 1;
    }
    let (code, out) = run(&["--batch", "1"], &input);
    assert_eq!(code, 0);
    assert_eq!(&out[..24], [IN_PROCESS, IN_PROCESS].concat().as_slice());
    if n == 3 {
        assert_eq!(&out[24..32], b"MFM1\x01\0\0\0");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An NE .fon file whose `faces` font resources share one FNT header whose face name runs from byte
/// 148 of the header for `name` bytes, then a NUL if `nul`, padded with 'A' to `size`.
fn fon_bomb(faces: u16, size: usize, name: usize, nul: bool) -> Vec<u8> {
    let mut d = vec![0u8; 64];
    d[0..2].copy_from_slice(b"MZ");
    d[60..64].copy_from_slice(&64u32.to_le_bytes());
    let mut ne = vec![0u8; 40];
    ne[0..2].copy_from_slice(b"NE");
    ne[36..38].copy_from_slice(&40u16.to_le_bytes());
    let font_at = 4096usize;
    let mut rt = Vec::new();
    rt.extend_from_slice(&4u16.to_le_bytes());
    rt.extend_from_slice(&0x8008u16.to_le_bytes());
    rt.extend_from_slice(&faces.to_le_bytes());
    rt.extend_from_slice(&[0; 4]);
    for _ in 0..faces {
        rt.extend_from_slice(&((font_at >> 4) as u16).to_le_bytes());
        rt.extend_from_slice(&[0; 10]);
    }
    rt.extend_from_slice(&0u16.to_le_bytes());
    ne[38..40].copy_from_slice(&((40 + rt.len()) as u16).to_le_bytes());
    d.extend_from_slice(&ne);
    d.extend_from_slice(&rt);
    d.resize(font_at, 0);
    let mut h = vec![0u8; 148];
    h[0..2].copy_from_slice(&0x300u16.to_le_bytes());
    h[2..6].copy_from_slice(&((size - font_at) as u32).to_le_bytes());
    h[68..70].copy_from_slice(&10u16.to_le_bytes());
    h[70..72].copy_from_slice(&96u16.to_le_bytes());
    h[72..74].copy_from_slice(&96u16.to_le_bytes());
    h[74..76].copy_from_slice(&11u16.to_le_bytes());
    h[88..90].copy_from_slice(&13u16.to_le_bytes());
    h[95] = 0x20;
    h[96] = 0xff;
    h[105..109].copy_from_slice(&148u32.to_le_bytes());
    d.extend_from_slice(&h);
    d.resize(d.len() + name, b'F');
    if nul {
        d.push(0);
    }
    d.resize(size, b'A');
    d
}

/// The batch's exit status, standard output, peak memory in bytes and wall time.
fn run_measured(input: &[u8]) -> (i32, Vec<u8>, u64, std::time::Duration) {
    use std::io::Read;
    let t = std::time::Instant::now();
    #[allow(
        clippy::zombie_processes,
        reason = "reaped by wait4 below, which also reports its peak memory"
    )]
    let mut child = Command::new(BIN)
        .args(["--batch", "1"])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    writer.join().unwrap();
    let mut status = 0;
    // SAFETY: rusage is a plain C struct of integers, for which all zero bytes are valid.
    let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
    // SAFETY: waits for our own child, whose pid stays valid until it is reaped here.
    let reaped = unsafe { libc::wait4(child.id() as i32, &mut status, 0, &mut usage) };
    assert_eq!(reaped, child.id() as i32);
    let peak = if cfg!(target_os = "macos") {
        usage.ru_maxrss as u64
    } else {
        usage.ru_maxrss as u64 * 1024
    };
    assert!(libc::WIFEXITED(status), "{status:#x}");
    (libc::WEXITSTATUS(status), out, peak, t.elapsed())
}

/// The .fon name bomb: an 8 MiB file whose 256 faces share one header and
/// one name without a NUL. Before the fix every face copied the whole name (2.1 GB RSS); now the
/// name scan stops at 64 KiB and the file answers in-process. A face name near the payload limit
/// is still answered (16 faces of 64 KiB payload; few, so a debug build under load stays inside the deadline).
#[test]
fn the_fon_name_bomb_stays_small() {
    let dir = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("vmmate-fontmetrics-bomb-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (bomb, big) = (dir.join("bomb.fon"), dir.join("big.fon"));
    std::fs::write(&bomb, fon_bomb(256, 8 << 20, (8 << 20) - 4096 - 148, false)).unwrap();
    std::fs::write(&big, fon_bomb(16, 1 << 20, 16358, true)).unwrap();
    let input = [
        request(bomb.to_str().unwrap().as_bytes()),
        request(big.to_str().unwrap().as_bytes()),
    ]
    .concat();
    let (code, out, peak, took) = run_measured(&input);
    assert_eq!(code, 0);
    assert_eq!(&out[..12], IN_PROCESS);
    assert_eq!(&out[12..24], b"MFM1\x01\0\0\0\x10\0\0\0");
    eprintln!(
        "fon bomb: {} bytes out, peak {} MiB, {took:?}",
        out.len(),
        peak >> 20
    );
    assert!(peak < 128 << 20, "peak {peak}");
    assert!(took < std::time::Duration::from_secs(3), "{took:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Exit status of the helper started with `stdout` as its standard output.
fn run_to(args: &[&str], input: &[u8], stdout: Stdio) -> i32 {
    let mut child = Command::new(BIN)
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait().unwrap().code().unwrap_or(-1)
}

/// A pipe whose reading end is already closed.
fn broken_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    writer.into()
}

/// Standard output closed when the helper starts, or a pipe nobody reads: exit 4 for
/// `--version` and for a batch (contract section 2).
#[test]
fn closed_standard_output_exits_4() {
    use std::os::unix::process::CommandExt;
    for args in [&["--version"][..], &["--batch", "1"]] {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .env_clear()
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: close(2) is async-signal-safe; it runs in the child between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::close(1);
                Ok(())
            });
        }
        assert_eq!(cmd.status().unwrap().code(), Some(4), "{args:?} closed");
        let input = request(b"/nonexistent/a.ttf");
        assert_eq!(
            run_to(args, &input, broken_pipe()),
            4,
            "{args:?} broken pipe"
        );
    }
    assert_eq!(run_to(&["--version"], b"", Stdio::null()), 0);
    assert_eq!(
        run_to(
            &["--batch", "1"],
            &request(b"/nonexistent/a.ttf"),
            Stdio::null()
        ),
        0
    );
}
