//! The pipe protocol of a persistent helper (`vmmate-helper.exe NUL serve`): the
//! controller writes requests to the helper's stdin and reads replies from its stdout, so
//! a request costs a pipe round trip instead of starting a Wine process (~130-150 ms under
//! Rosetta). Shared by the helper and the controller (included via `#[path]`).
//!
//! Request: u32 LE argument count (1..=MAX_ARGS), then per argument a u32 LE byte length
//! (<= MAX_ARG) and that many UTF-8 bytes: the same command and arguments the one-shot
//! helper takes after its output path.
//! Reply: u32 LE status (0 = ok, else the bytes are an error JSON), u32 LE length
//! (<= MAX_REPLY), then the bytes (JSON, or a BMP for `screenshot`).

#![allow(
    dead_code,
    reason = "shared by the helper and the controller via #[path]; each uses one side of the protocol"
)]

use std::io::{self, Read};

pub const MAX_ARGS: usize = 16;
pub const MAX_ARG: usize = 1 << 20;
/// Same cap as the controller's guest files: a full-screen 7680x4320 BMP does not fit
/// and is refused as before.
pub const MAX_REPLY: usize = 64 << 20;

/// A serving helper exits after this long without a request (a Wine process costs ~10 MB
/// under Rosetta; an idle environment should not keep paying it).
pub const IDLE_EXIT_MS: u32 = 60_000;
/// The controller sends nothing to a helper idle this long and starts a fresh one
/// instead, so a request never races the helper's idle exit.
pub const REUSE_MAX_IDLE_MS: u64 = 50_000;

/// Prefix of the error a `sync` request gets for a window of the other bitness: the hook
/// DLL runs in the target process and must match it, so the controller asks the helper of
/// the other bitness (nothing was posted).
pub const ARCH_MISMATCH: &str = "arch mismatch";

pub fn encode_request(args: &[&[u8]]) -> io::Result<Vec<u8>> {
    if args.is_empty() || args.len() > MAX_ARGS || args.iter().any(|a| a.len() > MAX_ARG) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "helper request too large",
        ));
    }
    let mut out = Vec::with_capacity(4 + args.iter().map(|a| 4 + a.len()).sum::<usize>());
    out.extend_from_slice(&(args.len() as u32).to_le_bytes());
    for a in args {
        out.extend_from_slice(&(a.len() as u32).to_le_bytes());
        out.extend_from_slice(a);
    }
    Ok(out)
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

/// The next request, or None at a clean end of input (the controller closed the pipe).
pub fn read_request(r: &mut impl Read) -> io::Result<Option<Vec<String>>> {
    let mut b = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut b[got..])? {
            0 if got == 0 => return Ok(None),
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => got += n,
        }
    }
    let n = u32::from_le_bytes(b) as usize;
    if n == 0 || n > MAX_ARGS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad argument count",
        ));
    }
    let mut args = Vec::with_capacity(n);
    for _ in 0..n {
        let len = read_u32(r)? as usize;
        if len > MAX_ARG {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "argument too long",
            ));
        }
        let mut a = vec![0u8; len];
        r.read_exact(&mut a)?;
        args.push(
            String::from_utf8(a)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "argument not UTF-8"))?,
        );
    }
    Ok(Some(args))
}

/// Status bit: this helper exits after the reply (an activation worker stayed blocked, fg.rs);
/// the controller must not reuse it. The low bits are the status proper.
pub const STATUS_RESTART: u32 = 0x100;

/// Status bit: nothing ran because this helper's desktop was closed (`desktop.rs`); the
/// helper exits after this reply and the controller should ask a fresh helper once.
///
/// Compatibility: the helper sends `1 | STATUS_RESTART | STATUS_DESKTOP_CLOSED` with an
/// error JSON body. An older controller only masks `STATUS_RESTART`, so it still treats the
/// helper as leaving (kills it instead of pooling it) and sees a non-zero status with the
/// error JSON. An older helper never sets `STATUS_DESKTOP_CLOSED`, so a newer controller
/// behaves unchanged with it.
pub const STATUS_DESKTOP_CLOSED: u32 = 0x200;

/// (status proper, whether the helper exits after this reply, whether nothing ran because
/// its desktop was closed) of a reply status.
pub fn split_status(status: u32) -> (u32, bool, bool) {
    let desktop_closed = status & STATUS_DESKTOP_CLOSED != 0;
    let leaving = desktop_closed || status & STATUS_RESTART != 0;
    (
        status & !(STATUS_RESTART | STATUS_DESKTOP_CLOSED),
        leaving,
        desktop_closed,
    )
}

pub fn reply_header(status: u32, len: usize) -> [u8; 8] {
    let mut h = [0u8; 8];
    h[..4].copy_from_slice(&status.to_le_bytes());
    h[4..].copy_from_slice(&(len as u32).to_le_bytes());
    h
}

/// (status, length) of a reply header; a length over MAX_REPLY is refused.
pub fn parse_reply_header(h: &[u8; 8]) -> Result<(u32, usize), String> {
    let status = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
    let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
    if len > MAX_REPLY {
        return Err(format!("helper reply of {len} bytes is over the cap"));
    }
    Ok((status, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip_and_end_cleanly() {
        let mut buf = encode_request(&[b"click", b"65802", "é\n\"x".as_bytes(), b""]).unwrap();
        buf.extend(encode_request(&[b"windows"]).unwrap());
        let mut r = &buf[..];
        assert_eq!(
            read_request(&mut r).unwrap().unwrap(),
            vec!["click", "65802", "é\n\"x", ""]
        );
        assert_eq!(read_request(&mut r).unwrap().unwrap(), vec!["windows"]);
        assert!(read_request(&mut r).unwrap().is_none());
    }

    #[test]
    fn bad_requests_are_refused() {
        assert!(encode_request(&[]).is_err());
        let big = vec![b'a'; MAX_ARG + 1];
        assert!(encode_request(&[&big]).is_err());
        let mut r: &[u8] = &[0, 0, 0, 0];
        assert!(read_request(&mut r).is_err(), "zero arguments");
        let mut r: &[u8] = &[1, 0, 0, 0, 0xff, 0xff, 0xff, 0x7f];
        assert!(read_request(&mut r).is_err(), "argument too long");
        let mut r: &[u8] = &[1, 0, 0, 0, 2, 0, 0, 0, 0xff, 0xfe];
        assert!(read_request(&mut r).is_err(), "not UTF-8");
        let mut r: &[u8] = &[1, 0];
        assert!(read_request(&mut r).is_err(), "truncated count");
    }

    #[test]
    fn reply_headers_are_capped() {
        assert_eq!(parse_reply_header(&reply_header(1, 42)), Ok((1, 42)));
        assert!(parse_reply_header(&reply_header(0, MAX_REPLY + 1)).is_err());
    }

    #[test]
    fn status_flags_are_split_off_the_status() {
        assert_eq!(split_status(0), (0, false, false));
        assert_eq!(split_status(1), (1, false, false));
        assert_eq!(split_status(STATUS_RESTART), (0, true, false));
        assert_eq!(split_status(STATUS_RESTART | 1), (1, true, false));
        assert_eq!(split_status(STATUS_DESKTOP_CLOSED), (0, true, true));
        assert_eq!(split_status(STATUS_DESKTOP_CLOSED | 1), (1, true, true));
        let wire = 1 | STATUS_RESTART | STATUS_DESKTOP_CLOSED;
        assert_eq!(split_status(wire), (1, true, true));
        // An older controller only strips STATUS_RESTART: it still sees leaving = true and a
        // non-zero status proper so it kills the helper and reports the error JSON.
        assert_ne!(wire & STATUS_RESTART, 0);
        assert_ne!(wire & !STATUS_RESTART, 0);
    }
}
