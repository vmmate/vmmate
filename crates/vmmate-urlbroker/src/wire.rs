//! The one-line protocol between the environment's winebrowser (engine lane patch) and the broker.
//!
//! Request: `OPEN\t<from>\t<url>\n`, at most [`MAX_REQUEST`] bytes, one per connection. `<from>` is
//! the opener's executable file name as the guest claims it: logged only, never trusted.
//! Reply: `OK open\n`, `OK prompt\n` or `NO <reason>\n`; the broker then closes.

use std::io::{self, Read};
use std::time::{Duration, Instant};

pub const MAX_FROM: usize = 64;
/// A request line, its newline included.
pub const MAX_REQUEST: usize = crate::url::MAX_URL + 128;
/// The whole request must arrive within this (a total deadline, not per read).
pub const READ_DEADLINE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub from: String,
    pub url: Vec<u8>,
}

/// The request line winebrowser sends (its C twin is in the lane patch).
pub fn format_request(from: &str, url: &[u8]) -> Vec<u8> {
    let mut v = b"OPEN\t".to_vec();
    v.extend_from_slice(from.as_bytes());
    v.push(b'\t');
    v.extend_from_slice(url);
    v.push(b'\n');
    v
}

/// `from` as it is logged: at most [`MAX_FROM`] bytes; letters, digits, `.`, `-`, `_` and space
/// kept, every other byte `_`; `-` when empty.
pub fn sanitize_from(b: &[u8]) -> String {
    let s: String = b
        .iter()
        .take(MAX_FROM)
        .map(|&c| {
            if c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_' | b' ') {
                c as char
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() { "-".into() } else { s }
}

/// Parse a request line (without its newline).
pub fn parse_request(line: &[u8]) -> Option<Request> {
    let rest = line.strip_prefix(b"OPEN\t")?;
    let tab = rest.iter().position(|&b| b == b'\t')?;
    let (from, url) = (&rest[..tab], &rest[tab + 1..]);
    if url.contains(&b'\n') {
        return None;
    }
    Some(Request {
        from: sanitize_from(from),
        url: url.to_vec(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    Open,
    Prompt,
    /// `scheme`, `syntax`, `host`, `length`, `rate`, `busy` or `open` (LaunchServices failed).
    No(&'static str),
}

impl Reply {
    pub fn line(self) -> String {
        match self {
            Reply::Open => "OK open\n".into(),
            Reply::Prompt => "OK prompt\n".into(),
            Reply::No(r) => format!("NO {r}\n"),
        }
    }
}

/// Read one request line from `s` within `deadline` in total and at most [`MAX_REQUEST`] bytes:
/// Ok(None) when the peer closed before a newline, TimedOut when the deadline passed,
/// InvalidData when the line is too long.
#[cfg(unix)]
pub fn read_request(
    s: &mut std::os::unix::net::UnixStream,
    deadline: Duration,
) -> io::Result<Option<Vec<u8>>> {
    let end = Instant::now() + deadline;
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // macOS refuses SO_RCVTIMEO (EINVAL) on a socket whose peer has closed: its read cannot
        // block then, so it goes on without one
        if let Err(e) = s.set_read_timeout(Some(left))
            && e.raw_os_error() != Some(libc::EINVAL)
        {
            return Err(e);
        }
        let n = match s.read(&mut chunk) {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.iter().position(|&b| b == b'\n') {
            buf.truncate(i);
            return Ok(Some(buf));
        }
        if buf.len() >= MAX_REQUEST {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let line = format_request("Battle.net.exe", b"https://battle.net/x?a=1");
        assert_eq!(line.last(), Some(&b'\n'));
        let r = parse_request(&line[..line.len() - 1]).unwrap();
        assert_eq!(r.from, "Battle.net.exe");
        assert_eq!(r.url, b"https://battle.net/x?a=1");
        // a tab in the URL stays in the URL (and the URL parser refuses it)
        let r = parse_request(b"OPEN\tx\thttps://a.com/\tb").unwrap();
        assert_eq!(r.url, b"https://a.com/\tb");
    }

    #[test]
    fn refuses_other_lines() {
        for l in [
            &b""[..],
            b"OPEN",
            b"OPEN\tx",
            b"open\tx\thttps://a.com",
            b"GET / HTTP/1.1",
            b"OPEN\tx\ta\nb",
        ] {
            assert_eq!(parse_request(l), None, "{l:?}");
        }
    }

    #[test]
    fn from_is_sanitised() {
        assert_eq!(
            sanitize_from(b"Epic Games Launcher.exe"),
            "Epic Games Launcher.exe"
        );
        assert_eq!(sanitize_from(b"a/b\\c\x1b[31m\xff"), "a_b_c__31m_");
        assert_eq!(sanitize_from(b""), "-");
        assert_eq!(sanitize_from(&[b'a'; 200]).len(), MAX_FROM);
    }

    #[test]
    fn replies() {
        assert_eq!(Reply::Open.line(), "OK open\n");
        assert_eq!(Reply::Prompt.line(), "OK prompt\n");
        assert_eq!(Reply::No("rate").line(), "NO rate\n");
    }

    #[cfg(unix)]
    #[test]
    fn read_limits() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        let (mut a, mut b) = UnixStream::pair().unwrap();
        a.write_all(b"OPEN\tx\thttps://a.com/\nrest").unwrap();
        assert_eq!(
            read_request(&mut b, READ_DEADLINE).unwrap().unwrap(),
            b"OPEN\tx\thttps://a.com/"
        );
        // closed before a newline
        let (mut a, mut b) = UnixStream::pair().unwrap();
        a.write_all(b"OPEN").unwrap();
        drop(a);
        assert_eq!(read_request(&mut b, READ_DEADLINE).unwrap(), None);
        // too long
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let _ = a.write_all(&vec![b'x'; MAX_REQUEST + 10]);
            a
        });
        assert_eq!(
            read_request(&mut b, READ_DEADLINE).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        drop(b);
        drop(t.join());
        // a slow sender gets the total deadline, not one per read
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            for _ in 0..20 {
                if a.write_all(b"O").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let t0 = Instant::now();
        let e = read_request(&mut b, Duration::from_millis(300)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(
            t0.elapsed() < Duration::from_millis(900),
            "{:?}",
            t0.elapsed()
        );
        drop(b);
        t.join().unwrap();
    }
}
