// SPDX-License-Identifier: LGPL-2.1-or-later
//! One DNS query, as res_query/res_send make it, with per-call state only: a fresh UDP socket per
//! attempt (connected to the server, so the kernel drops datagrams from anyone else; the source
//! port is the kernel's ephemeral pick), a random ID, answers taken only when they match the ID and
//! the question, TCP when the answer is truncated (unless the caller accepts truncation) or when
//! the caller asks for TCP only. The schedule is glibc's res_send: `attempts` rounds over the
//! servers, waiting `timeout << round` seconds (divided by the server count after the first round,
//! at least 1 s); SERVFAIL, NOTIMP and REFUSED move on to the next server; a server that refused
//! the connection is skipped for the rest of the query. The status rules are res_query's: an
//! answer counts only with NOERROR and at least one answer record.

use crate::stats::{Counter, bump};
use crate::wire;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Opts {
    /// DNS_QUERY_USE_TCP_ONLY (RES_USEVC)
    pub tcp_only: bool,
    /// DNS_QUERY_ACCEPT_TRUNCATED_RESPONSE (RES_IGNTC)
    pub accept_truncated: bool,
    /// RD unless DNS_QUERY_NO_RECURSION
    pub recurse: bool,
}

/// res_query's failures, by the h_errno it would set
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fail {
    /// NXDOMAIN
    HostNotFound,
    /// NOERROR without answer records
    NoData,
    /// SERVFAIL, a timeout, or no server reachable
    TryAgain,
    /// FORMERR, NOTIMP, REFUSED and the other rcodes, or a name res_mkquery cannot encode
    NoRecovery,
}

/// The largest message we read (a TCP length prefix is 16 bits)
const MAX_MSG: usize = 65535;

pub fn query(
    servers: &[SocketAddr],
    name: &[u8],
    qtype: u16,
    opts: Opts,
    timeout: Duration,
    attempts: u32,
) -> Result<Vec<u8>, Fail> {
    bump(Counter::Queries);
    let qname = wire::encode_name(name).map_err(|_| Fail::NoRecovery)?;
    if servers.is_empty() {
        return Err(Fail::TryAgain);
    }
    let msg = wire::encode_query(
        random_id().ok_or(Fail::TryAgain)?,
        &qname,
        qtype,
        opts.recurse,
    );
    let base = timeout.as_secs().max(1);
    let mut bad = [false; 8];
    for round in 0..attempts.max(1) {
        for (i, &srv) in servers.iter().enumerate().take(bad.len()) {
            if bad[i] {
                continue;
            }
            if round > 0 {
                bump(Counter::Retries);
            }
            let wait = (base << round.min(8)) / if round > 0 { servers.len() as u64 } else { 1 };
            let wait = Duration::from_secs(wait.max(1));
            let got = if opts.tcp_only {
                tcp(srv, &msg, timeout.max(Duration::from_secs(1)))
            } else {
                match udp(srv, &msg, wait) {
                    Ok(r) if wire::header(&r).is_some_and(|h| h.tc) && !opts.accept_truncated => {
                        bump(Counter::Truncations);
                        tcp(srv, &msg, timeout.max(Duration::from_secs(1)))
                    }
                    other => other,
                }
            };
            match got {
                Ok(r) => {
                    let Some(h) = wire::header(&r) else { continue };
                    match h.rcode {
                        wire::RCODE_SERVFAIL | wire::RCODE_NOTIMP | wire::RCODE_REFUSED => continue,
                        _ => return finish(r, h),
                    }
                }
                Err(Gone::Refused) => bad[i] = true,
                Err(Gone::Timeout) => bump(Counter::Timeouts),
                Err(Gone::Other) => {}
            }
        }
    }
    Err(Fail::TryAgain)
}

fn finish(r: Vec<u8>, h: wire::Header) -> Result<Vec<u8>, Fail> {
    match h.rcode {
        wire::RCODE_NOERROR if h.ancount > 0 => Ok(r),
        wire::RCODE_NOERROR => Err(Fail::NoData),
        wire::RCODE_NXDOMAIN => Err(Fail::HostNotFound),
        _ => Err(Fail::NoRecovery),
    }
}

enum Gone {
    Timeout,
    Refused,
    Other,
}

fn io(e: std::io::Error) -> Gone {
    match e.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => Gone::Timeout,
        ErrorKind::ConnectionRefused => Gone::Refused,
        _ => Gone::Other,
    }
}

fn unspecified(srv: SocketAddr) -> SocketAddr {
    match srv.ip() {
        IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    }
}

fn udp(srv: SocketAddr, msg: &[u8], wait: Duration) -> Result<Vec<u8>, Gone> {
    let s = UdpSocket::bind(unspecified(srv)).map_err(io)?;
    s.connect(srv).map_err(io)?;
    bump(Counter::UdpSends);
    s.send(msg).map_err(io)?;
    let deadline = Instant::now() + wait;
    let mut buf = vec![0u8; MAX_MSG];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Gone::Timeout);
        }
        s.set_read_timeout(Some(left)).map_err(io)?;
        let n = s.recv(&mut buf).map_err(io)?;
        let r = &buf[..n];
        if takes(r, msg) {
            return Ok(r.to_vec());
        }
    }
}

fn tcp(srv: SocketAddr, msg: &[u8], timeout: Duration) -> Result<Vec<u8>, Gone> {
    bump(Counter::TcpExchanges);
    let mut s = TcpStream::connect_timeout(&srv, timeout).map_err(io)?;
    s.set_read_timeout(Some(timeout)).map_err(io)?;
    s.set_write_timeout(Some(timeout)).map_err(io)?;
    let len = u16::try_from(msg.len()).map_err(|_| Gone::Other)?;
    let framed = [len.to_be_bytes().as_slice(), msg].concat();
    s.write_all(&framed).map_err(io)?;
    let deadline = Instant::now() + timeout;
    let mut lb = [0u8; 2];
    read_by(&mut s, &mut lb, deadline)?;
    let n = usize::from(u16::from_be_bytes(lb));
    let mut r = vec![0u8; n];
    read_by(&mut s, &mut r, deadline)?;
    if takes(&r, msg) {
        Ok(r)
    } else {
        Err(Gone::Other)
    }
}

/// An answer we take: it answers our query, and its records walk within its bytes (a malformed one
/// counts as no answer, so the next server is asked). A truncated answer may end mid-record:
/// its question is enough, since TCP or the caller's acceptance of truncation decides next.
fn takes(r: &[u8], msg: &[u8]) -> bool {
    wire::answers(r, msg) && (wire::walk(r).is_some() || wire::header(r).is_some_and(|h| h.tc))
}

/// Fills `buf` by `deadline`: the whole exchange has one time limit, so a server that sends a byte
/// at a time cannot hold the caller's thread past it
fn read_by(s: &mut TcpStream, buf: &mut [u8], deadline: Instant) -> Result<(), Gone> {
    let mut got = 0;
    while got < buf.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Gone::Timeout);
        }
        s.set_read_timeout(Some(left)).map_err(io)?;
        match s.read(&mut buf[got..]) {
            Ok(0) => return Err(Gone::Other),
            Ok(n) => got += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(io(e)),
        }
    }
    Ok(())
}

/// A query ID from the OS entropy source (getentropy), so an off-path sender cannot predict it;
/// None when the source fails (no query is sent with a guessable ID)
pub fn random_id() -> Option<u16> {
    let mut b = [0u8; 2];
    // SAFETY: a writable two-byte buffer
    (unsafe { libc::getentropy(b.as_mut_ptr().cast(), b.len()) } == 0)
        .then(|| u16::from_ne_bytes(b))
}
