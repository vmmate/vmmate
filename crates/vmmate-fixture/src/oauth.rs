//! `--oauth <port> <out>` (URL broker block U3, docs/designs/url-broker.md §13): an app's loopback
//! sign-in (RFC 8252 §7.3) against scripts/fake-oauth.py on the Mac's 127.0.0.1:<port>. It listens
//! on an ephemeral 127.0.0.1 port, opens
//! `http://127.0.0.1:<port>/authorize?...&redirect_uri=http://127.0.0.1:<cb>/callback/&state=<s>`
//! through ShellExecuteW (Wine's winebrowser, which hands it to the URL broker), and waits up to
//! 15 s for the browser's GET of the callback. The state holds `~`, which no base64 or host
//! reading takes, so the broker's part rules always let the page open (a vmmate-urlbroker test
//! checks this URL's shape). It answers `200 ok` and writes one JSON line to
//! `<out>`: `{"ok", "code", "state_ok", "ms", "shell"}`; exit 0 when a code came back with its state.

use std::ffi::c_void;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteW(
        hwnd: *mut c_void,
        op: *const u16,
        file: *const u16,
        params: *const u16,
        dir: *const u16,
        show: i32,
    ) -> *mut c_void;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The value of `name` in a query string (no decoding: the fake server sends plain tokens).
fn param<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query
        .split('&')
        .find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='))
}

pub fn run(port: &str, out: &str) -> i32 {
    let report = |line: String| {
        println!("{line}");
        let _ = std::fs::write(out, format!("{line}\n"));
    };
    let Ok(port) = port.parse::<u16>() else {
        report(r#"{"ok":false,"error":"port"}"#.into());
        return 2;
    };
    let l = match TcpListener::bind("127.0.0.1:0") {
        Ok(l) => l,
        Err(e) => {
            report(format!(r#"{{"ok":false,"error":"bind {e}"}}"#));
            return 1;
        }
    };
    let cb = l.local_addr().map(|a| a.port()).unwrap_or(0);
    let state = format!(
        "s~{:x}~{:x}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    );
    let url = format!(
        "http://127.0.0.1:{port}/authorize?response_type=code&client_id=vmmate-test&redirect_uri=http%3A%2F%2F127.0.0.1%3A{cb}%2Fcallback%2F&state={state}"
    );
    let t0 = Instant::now();
    let (op, file) = (wide("open"), wide(&url));
    // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call; null is allowed for
    // the window, parameters and directory.
    let shell = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        )
    } as usize;
    if l.set_nonblocking(true).is_err() {
        return 1;
    }
    while t0.elapsed() < Duration::from_secs(15) {
        let Ok((mut c, _)) = l.accept() else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        let _ = c.set_nonblocking(false);
        let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
        let mut req = Vec::new();
        let mut b = [0u8; 1024];
        while req.len() < 16 * 1024 && !req.windows(4).any(|w| w == b"\r\n\r\n") {
            match c.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => req.extend_from_slice(&b[..n]),
            }
        }
        let head = String::from_utf8_lossy(&req);
        let target = head
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("GET "))
            .and_then(|l| l.split(' ').next())
            .unwrap_or("");
        let Some(query) = target.strip_prefix("/callback/?") else {
            let _ = c.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            continue;
        };
        let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        let code = param(query, "code").unwrap_or("");
        let state_ok = param(query, "state") == Some(state.as_str());
        let ok = !code.is_empty()
            && code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && state_ok;
        report(format!(
            r#"{{"ok":{ok},"code":"{}","state_ok":{state_ok},"ms":{},"shell":{shell},"cb":{cb}}}"#,
            if ok { code } else { "" },
            t0.elapsed().as_millis()
        ));
        return if ok { 0 } else { 1 };
    }
    report(format!(
        r#"{{"ok":false,"error":"no callback in 15 s","shell":{shell},"cb":{cb}}}"#
    ));
    1
}
