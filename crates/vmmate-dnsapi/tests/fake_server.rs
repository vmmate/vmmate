// SPDX-License-Identifier: LGPL-2.1-or-later
//! The query path against an in-process fake DNS server (UDP and TCP on 127.0.0.1, one port):
//! answers, CNAME chains, NXDOMAIN, NODATA, SERVFAIL failover, truncation and the TCP retry, TCP
//! only, timeouts, spoofed IDs, oversize answers cut to the caller's buffer, and a 64-thread stress
//! of queries and list reads (Chromium's network threads at once).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use vmmate_dnsapi::client::{self, Fail, Opts};
use vmmate_dnsapi::conf;
use vmmate_dnsapi::unix::{self, Env};
use vmmate_dnsapi::wire;

type Behave = dyn Fn(&[u8], bool) -> Vec<Vec<u8>> + Send + Sync;

struct Fake {
    addr: SocketAddr,
    udp_hits: Arc<AtomicUsize>,
    tcp_hits: Arc<AtomicUsize>,
}

/// A UDP socket and a TCP listener on one port. The kernel picks the UDP port; that number can
/// be taken on TCP (another test's outgoing connection), so a pair that does not bind is retried.
fn bind_pair() -> (UdpSocket, TcpListener) {
    for _ in 0..100 {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        match TcpListener::bind(udp.local_addr().unwrap()) {
            Ok(tcp) => return (udp, tcp),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(e) => panic!("tcp bind: {e}"),
        }
    }
    panic!("no port free on both UDP and TCP in 100 tries");
}

fn fake(behave: Arc<Behave>) -> Fake {
    let (udp, tcp) = bind_pair();
    let addr = udp.local_addr().unwrap();
    let (uh, th) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (b, h) = (behave.clone(), uh.clone());
    std::thread::spawn(move || {
        let mut buf = [0u8; 512];
        while let Ok((n, from)) = udp.recv_from(&mut buf) {
            h.fetch_add(1, Ordering::SeqCst);
            let (b, out, q) = (b.clone(), udp.try_clone().unwrap(), buf[..n].to_vec());
            std::thread::spawn(move || {
                for r in b(&q, false) {
                    let _ = out.send_to(&r, from);
                }
            });
        }
    });
    let h = th.clone();
    std::thread::spawn(move || {
        for s in tcp.incoming() {
            let Ok(mut s) = s else { continue };
            h.fetch_add(1, Ordering::SeqCst);
            let b = behave.clone();
            std::thread::spawn(move || {
                let mut lb = [0u8; 2];
                if s.read_exact(&mut lb).is_err() {
                    return;
                }
                let mut q = vec![0u8; usize::from(u16::from_be_bytes(lb))];
                if s.read_exact(&mut q).is_err() {
                    return;
                }
                for r in b(&q, true) {
                    let _ = s.write_all(&(r.len() as u16).to_be_bytes());
                    let _ = s.write_all(&r);
                }
            });
        }
    });
    Fake {
        addr,
        udp_hits: uh,
        tcp_hits: th,
    }
}

/// A response to `q` with `rcode`, TC when `tc`, and `rrs` (name pointer to the question,
/// type, rdata) as answers
fn reply(q: &[u8], rcode: u8, tc: bool, rrs: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut r = q.to_vec();
    r[2] |= 0x80 | if tc { 0x02 } else { 0 };
    r[3] = 0x80 | rcode;
    r[6..8].copy_from_slice(&(rrs.len() as u16).to_be_bytes());
    for (t, data) in rrs {
        r.extend_from_slice(&[0xc0, 12]);
        r.extend_from_slice(&t.to_be_bytes());
        r.extend_from_slice(&[0, 1, 0, 0, 0, 60]);
        r.extend_from_slice(&(data.len() as u16).to_be_bytes());
        r.extend_from_slice(data);
    }
    r
}

fn a(ip: [u8; 4]) -> (u16, Vec<u8>) {
    (1, ip.to_vec())
}

const STD: Opts = Opts {
    tcp_only: false,
    accept_truncated: false,
    recurse: true,
};
const T1: Duration = Duration::from_secs(1);

fn q(f: &Fake, name: &str, opts: Opts) -> Result<Vec<u8>, Fail> {
    client::query(&[f.addr], name.as_bytes(), 1, opts, T1, 1)
}

#[test]
fn answers_and_cname_chains_pass_through_raw() {
    let f = fake(Arc::new(|q: &[u8], _| {
        let target = wire::encode_name(b"real.example").unwrap();
        vec![reply(q, 0, false, &[(5, target), a([10, 9, 8, 7])])]
    }));
    let r = q(&f, "alias.example", STD).unwrap();
    let (h, rrs) = wire::walk(&r).unwrap();
    assert_eq!((h.rcode, h.ancount, rrs.len()), (0, 2, 2));
    assert_eq!(rrs[0].rtype, 5);
    assert_eq!(&r[rrs[1].rdata.clone()], &[10, 9, 8, 7]);
    assert_eq!(r[2] & 0x01, 0x01, "RD was set in the query and echoed");
    let nr = q(
        &f,
        "alias.example",
        Opts {
            recurse: false,
            ..STD
        },
    )
    .unwrap();
    assert_eq!(nr[2] & 0x01, 0, "DNS_QUERY_NO_RECURSION clears RD");
}

#[test]
fn rcodes_map_like_res_query() {
    let f = fake(Arc::new(|q: &[u8], _| {
        let name = wire::read_name(q, 12).unwrap().0;
        let rc = match name.get(1) {
            Some(b'n') => 3,
            Some(b'e') => 0,
            Some(b'f') => 1,
            _ => 2,
        };
        vec![reply(q, rc, false, &[])]
    }));
    assert_eq!(q(&f, "nx.example", STD), Err(Fail::HostNotFound));
    assert_eq!(q(&f, "empty.example", STD), Err(Fail::NoData));
    assert_eq!(q(&f, "formerr.example", STD), Err(Fail::NoRecovery));
    assert_eq!(q(&f, "servfail.example", STD), Err(Fail::TryAgain));
    assert_eq!(q(&f, "bad..name", STD), Err(Fail::NoRecovery));
    assert_eq!(
        unix::status(Fail::HostNotFound),
        unix::DNS_ERROR_RCODE_NAME_ERROR
    );
    assert_eq!(unix::status(Fail::NoData), unix::DNS_ERROR_RCODE_NAME_ERROR);
    assert_eq!(
        unix::status(Fail::TryAgain),
        unix::DNS_ERROR_RCODE_SERVER_FAILURE
    );
    assert_eq!(
        unix::status(Fail::NoRecovery),
        unix::DNS_ERROR_RCODE_REFUSED
    );
}

#[test]
fn servfail_moves_on_to_the_next_server() {
    let bad = fake(Arc::new(|q: &[u8], _| vec![reply(q, 2, false, &[])]));
    let good = fake(Arc::new(|q: &[u8], _| {
        vec![reply(q, 0, false, &[a([1, 2, 3, 4])])]
    }));
    let r = client::query(&[bad.addr, good.addr], b"x.example", 1, STD, T1, 2).unwrap();
    assert_eq!(wire::header(&r).unwrap().ancount, 1);
    assert_eq!(
        (
            bad.udp_hits.load(Ordering::SeqCst),
            good.udp_hits.load(Ordering::SeqCst)
        ),
        (1, 1)
    );
}

#[test]
fn truncation_retries_over_tcp_unless_accepted() {
    let f = fake(Arc::new(|q: &[u8], tcp| {
        vec![reply(
            q,
            0,
            !tcp,
            &[a(if tcp { [2, 2, 2, 2] } else { [1, 1, 1, 1] })],
        )]
    }));
    let r = q(&f, "big.example", STD).unwrap();
    assert!(!wire::header(&r).unwrap().tc);
    assert_eq!(&r[r.len() - 4..], &[2, 2, 2, 2]);
    assert_eq!(
        (
            f.udp_hits.load(Ordering::SeqCst),
            f.tcp_hits.load(Ordering::SeqCst)
        ),
        (1, 1)
    );
    let r = q(
        &f,
        "big.example",
        Opts {
            accept_truncated: true,
            ..STD
        },
    )
    .unwrap();
    assert!(wire::header(&r).unwrap().tc);
    assert_eq!(f.tcp_hits.load(Ordering::SeqCst), 1);
    let r = q(
        &f,
        "big.example",
        Opts {
            tcp_only: true,
            ..STD
        },
    )
    .unwrap();
    assert_eq!(&r[r.len() - 4..], &[2, 2, 2, 2]);
    assert_eq!(
        (
            f.udp_hits.load(Ordering::SeqCst),
            f.tcp_hits.load(Ordering::SeqCst)
        ),
        (2, 2)
    );
}

#[test]
fn silence_times_out_with_glibcs_schedule() {
    let f = fake(Arc::new(|_: &[u8], _| Vec::new()));
    let t0 = Instant::now();
    assert_eq!(
        client::query(&[f.addr], b"slow.example", 1, STD, T1, 2),
        Err(Fail::TryAgain)
    );
    let took = t0.elapsed();
    assert_eq!(f.udp_hits.load(Ordering::SeqCst), 2, "one send per attempt");
    assert!(
        took >= Duration::from_millis(2900) && took < Duration::from_secs(15),
        "1 s then 2 s: {took:?}"
    );
}

#[test]
fn spoofed_and_mismatched_answers_are_ignored() {
    let f = fake(Arc::new(|q: &[u8], _| {
        let mut spoof = reply(q, 0, false, &[a([6, 6, 6, 6])]);
        spoof[0] ^= 0xff;
        let mut other = reply(q, 0, false, &[a([7, 7, 7, 7])]);
        let n = other.len();
        other[n - 20] = 28;
        let mut short = reply(q, 0, false, &[a([5, 5, 5, 5])]);
        short[7] = 2;
        vec![
            spoof,
            other,
            short,
            b"junk".to_vec(),
            reply(q, 0, false, &[a([8, 8, 8, 8])]),
        ]
    }));
    let r = q(&f, "spoof.example", STD).unwrap();
    assert_eq!(&r[r.len() - 4..], &[8, 8, 8, 8]);
}

#[test]
fn refused_connection_fails_fast() {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = s.local_addr().unwrap();
    drop(s);
    let t0 = Instant::now();
    assert_eq!(
        client::query(&[addr], b"x.example", 1, STD, Duration::from_secs(5), 2),
        Err(Fail::TryAgain)
    );
    assert!(
        t0.elapsed() < Duration::from_secs(4),
        "ICMP port unreachable ends the query"
    );
}

fn env_for(f: &Fake, conf_text: &str) -> Env {
    let mut c = conf::parse(conf_text.as_bytes(), None);
    c.timeout = 1;
    c.attempts = 1;
    Env {
        conf: Arc::new(c),
        netns: None,
        port: f.addr.port(),
    }
}

#[test]
fn oversize_tcp_answer_is_cut_to_the_callers_buffer() {
    let f = fake(Arc::new(|q: &[u8], tcp| {
        let n = if tcp { 600 } else { 1 };
        let rrs: Vec<_> = (0..n)
            .map(|i| a([10, 0, (i >> 8) as u8, i as u8]))
            .collect();
        vec![reply(q, 0, !tcp, &rrs)]
    }));
    let e = env_for(&f, "nameserver 127.0.0.1\n");
    let mut buf = vec![0u8; 4096 + 16];
    let mut len = 4096u32;
    // SAFETY: a NUL-terminated name, a 4096-byte buffer and its length
    let r = unsafe {
        unix::serve_query(
            &e,
            c"many.example".as_ptr().cast(),
            1,
            0,
            buf.as_mut_ptr(),
            &mut len,
        )
    };
    assert_eq!(
        (r, len),
        (unix::ERROR_SUCCESS, 30 + 254 * 16),
        "cut after the last whole record"
    );
    let (h, rrs) = wire::walk(&buf[..len as usize]).expect("a cut answer is whole records");
    assert_eq!(
        (h.ancount as usize, rrs.len()),
        (rrs.len(), (4096 - 30) / 16)
    );
    assert!(
        wire::header(&buf).unwrap().tc,
        "a cut answer says it is truncated"
    );
    assert!(
        buf[4096..].iter().all(|&b| b == 0),
        "nothing written past the buffer"
    );
}

#[test]
fn pextra_servers_apply_to_the_next_query_only() {
    let f = fake(Arc::new(|q: &[u8], _| {
        vec![reply(q, 0, false, &[a([4, 3, 2, 1])])]
    }));
    let e = env_for(&f, "nameserver 127.0.0.9\n");
    let arr = [1u32, u32::from_ne_bytes([127, 0, 0, 1])];
    let mut buf = [0u8; 512];
    let mut len = 512u32;
    // SAFETY: a one-entry IP4_ARRAY, then a valid name, buffer and length
    let r = unsafe {
        unix::serve_set_serverlist(arr.as_ptr());
        unix::serve_query(
            &e,
            c"x.example".as_ptr().cast(),
            1,
            0,
            buf.as_mut_ptr(),
            &mut len,
        )
    };
    assert_eq!(r, unix::ERROR_SUCCESS);
    assert_eq!(&buf[len as usize - 4..len as usize], &[4, 3, 2, 1]);
    len = 512;
    // SAFETY: as above; the slot was taken, so the configured 127.0.0.9 (nobody there) is asked
    let r = unsafe {
        unix::serve_query(
            &e,
            c"x.example".as_ptr().cast(),
            1,
            0,
            buf.as_mut_ptr(),
            &mut len,
        )
    };
    assert_eq!(r, unix::DNS_ERROR_RCODE_SERVER_FAILURE);
    assert_eq!(f.udp_hits.load(Ordering::SeqCst), 1);
}

#[test]
fn namespace_sends_nothing() {
    let f = fake(Arc::new(|q: &[u8], _| {
        vec![reply(q, 0, false, &[a([4, 3, 2, 1])])]
    }));
    let mut e = env_for(&f, "nameserver 127.0.0.1\n");
    e.netns = Some(Some([127, 0, 0, 1]));
    let arr = [1u32, u32::from_ne_bytes([127, 0, 0, 1])];
    let mut buf = [0u8; 512];
    let mut len = 512u32;
    // SAFETY: as above
    let r = unsafe {
        unix::serve_set_serverlist(arr.as_ptr());
        unix::serve_query(
            &e,
            c"x.example".as_ptr().cast(),
            1,
            0,
            buf.as_mut_ptr(),
            &mut len,
        )
    };
    assert_eq!(r, unix::DNS_ERROR_RCODE_SERVER_FAILURE);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        f.udp_hits.load(Ordering::SeqCst),
        0,
        "pExtra or not, the namespace sends nothing"
    );
}

#[test]
fn sixty_four_threads_query_and_read_lists_at_once() {
    let (live, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (l, p) = (live.clone(), peak.clone());
    let f = fake(Arc::new(move |q: &[u8], _| {
        p.fetch_max(l.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(20));
        l.fetch_sub(1, Ordering::SeqCst);
        let name = wire::read_name(q, 12).unwrap().0;
        vec![reply(q, 0, false, &[a([10, 0, name[1], name[2]])])]
    }));
    let mut e = env_for(&f, "nameserver 127.0.0.1\nsearch a.example b.example\n");
    Arc::get_mut(&mut e.conf).unwrap().timeout = 5;
    let e = Arc::new(e);
    let t0 = Instant::now();
    let threads: Vec<_> = (0..64u8)
        .map(|i| {
            let e = e.clone();
            std::thread::spawn(move || {
                for j in 0..8u8 {
                    let name =
                        std::ffi::CString::new(vec![b'a' + i % 26, b'a' + j, b'.', b'x']).unwrap();
                    let mut buf = [0u8; 512];
                    let mut len = 512u32;
                    // SAFETY: a valid name, buffer and length
                    let r = unsafe {
                        unix::serve_query(
                            &e,
                            name.as_ptr().cast(),
                            1,
                            0,
                            buf.as_mut_ptr(),
                            &mut len,
                        )
                    };
                    assert_eq!(r, unix::ERROR_SUCCESS);
                    assert_eq!(
                        &buf[len as usize - 2..len as usize],
                        &[b'a' + i % 26, b'a' + j]
                    );
                    let mut l = 0u32;
                    // SAFETY: a valid length, no buffers
                    unsafe {
                        assert_eq!(
                            unix::serve_serverlist(&e, 0, std::ptr::null_mut(), &mut l),
                            unix::ERROR_SUCCESS
                        );
                        assert_eq!(
                            unix::serve_searchlist(&e, std::ptr::null_mut(), &mut l),
                            unix::ERROR_SUCCESS
                        );
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let took = t0.elapsed();
    assert_eq!(f.udp_hits.load(Ordering::SeqCst), 64 * 8);
    // 512 queries of 20 ms each: one at a time (the C lock) would take 10 s and never have two
    // queries at the server at once
    let peak = peak.load(Ordering::SeqCst);
    eprintln!("64 threads x 8 queries: {took:?}, at most {peak} at the server at once");
    assert!(peak >= 8, "queries ran in parallel: peak {peak}, {took:?}");
}
#[test]
fn a_dripping_tcp_server_cannot_hold_the_thread_past_the_timeout() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            std::thread::spawn(move || {
                let mut q = [0u8; 64];
                let _ = s.read(&mut q);
                for _ in 0..100 {
                    std::thread::sleep(Duration::from_millis(300));
                    if s.write_all(&[0]).is_err() {
                        return;
                    }
                }
            });
        }
    });
    let t0 = Instant::now();
    let r = client::query(
        &[addr],
        b"drip.example",
        1,
        Opts {
            tcp_only: true,
            ..STD
        },
        T1,
        1,
    );
    assert_eq!(r, Err(Fail::TryAgain));
    assert!(
        t0.elapsed() < Duration::from_secs(4),
        "one deadline per exchange: {:?}",
        t0.elapsed()
    );
}
