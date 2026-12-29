//! The environment's private loopback (pro-tools gaps G2/G3, engine patches 0034/0035).
//!
//! - `--loopback <out>`: every check below, one `ok <step> ...` / `FAIL <step> ...` line each in
//!   `<out>` and on stdout; exit 0 only if all pass. TCP between two processes of the
//!   environment (the client is this exe with `--loopback-client`), a fixed port like SMA Sunny
//!   Explorer's 30100 bound on 0.0.0.0 and reached on 127.0.0.1, port conflicts, IPv6 ::1, UDP
//!   with the sender's address read back, datagrams to nowhere dropped, TCP to the outside
//!   refused, socket options, and the machine's own name resolved without DNS (G3).
//! - `--loopback-serve <port> <ms>`: listen on 127.0.0.1:<port> for <ms>, answering "pong".
//! - `--loopback-connect <port>`: one connect to 127.0.0.1:<port>; prints `connected` (exit 0)
//!   or `refused <error>` (exit 3). The e2e scenario runs it in a second environment while the
//!   first serves: environments must never see each other's ports.

use std::ffi::{CStr, c_char, c_void};
use std::io::{Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket,
};
use std::time::Duration;

#[repr(C)]
struct AddrInfo {
    flags: i32,
    family: i32,
    socktype: i32,
    protocol: i32,
    addrlen: usize,
    canonname: *mut c_char,
    addr: *mut c_void,
    next: *mut AddrInfo,
}

#[link(name = "ws2_32")]
unsafe extern "system" {
    fn gethostname(name: *mut c_char, len: i32) -> i32;
    fn getaddrinfo(
        node: *const c_char,
        service: *const c_char,
        hints: *const AddrInfo,
        res: *mut *mut AddrInfo,
    ) -> i32;
    fn freeaddrinfo(ai: *mut AddrInfo);
}

const AI_CANONNAME: i32 = 2;
const AF_INET: i32 = 2;

struct Report {
    lines: Vec<String>,
    failed: bool,
}

impl Report {
    fn check(&mut self, step: &str, r: Result<String, String>) {
        let line = match r {
            Ok(m) => format!("ok {step} {m}"),
            Err(m) => {
                self.failed = true;
                format!("FAIL {step} {m}")
            }
        };
        println!("{line}");
        self.lines.push(line);
    }
}

fn host_name() -> Result<String, String> {
    // std has started Winsock by the time this runs (a socket was made first).
    let mut buf = [0 as c_char; 256];
    // SAFETY: buf is valid for its length; gethostname NUL-terminates on success.
    if unsafe { gethostname(buf.as_mut_ptr(), buf.len() as i32) } != 0 {
        return Err("gethostname failed".into());
    }
    // SAFETY: NUL-terminated by gethostname.
    Ok(unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned())
}

/// getaddrinfo(name, AF_INET, AI_CANONNAME): (first IPv4 address, canonical name).
fn resolve_canon(name: &str) -> Result<(Ipv4Addr, String), String> {
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    let hints = AddrInfo {
        flags: AI_CANONNAME,
        family: AF_INET,
        socktype: 1,
        protocol: 6,
        addrlen: 0,
        canonname: std::ptr::null_mut(),
        addr: std::ptr::null_mut(),
        next: std::ptr::null_mut(),
    };
    let mut res = std::ptr::null_mut();
    // SAFETY: valid NUL-terminated name and hints; res is freed below.
    let rc = unsafe { getaddrinfo(c.as_ptr(), std::ptr::null(), &hints, &mut res) };
    if rc != 0 || res.is_null() {
        return Err(format!("getaddrinfo({name}) = {rc}"));
    }
    // SAFETY: res is a list getaddrinfo returned; sockaddr_in has the address at offset 4.
    let out = unsafe {
        let ai = &*res;
        let canon = if ai.canonname.is_null() {
            String::new()
        } else {
            CStr::from_ptr(ai.canonname).to_string_lossy().into_owned()
        };
        let a = std::slice::from_raw_parts(ai.addr.cast::<u8>().add(4), 4);
        (Ipv4Addr::new(a[0], a[1], a[2], a[3]), canon)
    };
    // SAFETY: from getaddrinfo above.
    unsafe { freeaddrinfo(res) };
    Ok(out)
}

fn echo_once(l: &TcpListener) -> Result<SocketAddr, String> {
    let (mut c, peer) = l.accept().map_err(|e| format!("accept: {e}"))?;
    c.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let mut b = [0u8; 4];
    c.read_exact(&mut b).map_err(|e| format!("read: {e}"))?;
    if &b != b"ping" {
        return Err(format!("got {b:?}"));
    }
    c.write_all(b"pong").map_err(|e| format!("write: {e}"))?;
    Ok(peer)
}

fn ping(addr: SocketAddr) -> Result<SocketAddr, String> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
        .map_err(|e| format!("connect {addr}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    s.write_all(b"ping").map_err(|e| format!("write: {e}"))?;
    let mut b = [0u8; 4];
    s.read_exact(&mut b).map_err(|e| format!("read: {e}"))?;
    if &b != b"pong" {
        return Err(format!("got {b:?}"));
    }
    s.local_addr().map_err(|e| e.to_string())
}

/// TCP between two processes: this one listens, a child connects.
fn cross_process() -> Result<String, String> {
    let l = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind: {e}"))?;
    let port = l.local_addr().map_err(|e| e.to_string())?.port();
    if port == 0 {
        return Err("port 0 after bind".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let child = std::process::Command::new(exe)
        .args(["--loopback-client", &port.to_string()])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let peer = echo_once(&l)?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
        return Err(format!("client: {said}"));
    }
    // The child prints its own local address; the server must see the same as the peer.
    if peer.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) || said != peer.to_string() {
        return Err(format!("peer {peer}, client says {said}"));
    }
    Ok(format!("127.0.0.1:{port} <- {peer} (another process)"))
}

fn fixed_port() -> Result<String, String> {
    let l = TcpListener::bind("0.0.0.0:30100").map_err(|e| format!("bind 0.0.0.0:30100: {e}"))?;
    let local = l.local_addr().map_err(|e| e.to_string())?;
    if local != "0.0.0.0:30100".parse::<SocketAddr>().unwrap() {
        return Err(format!("getsockname {local}"));
    }
    let t = std::thread::spawn(move || {
        let r = echo_once(&l);
        (l, r)
    });
    let me = ping("127.0.0.1:30100".parse().unwrap())?;
    let (l, served) = t.join().map_err(|_| "server thread".to_string())?;
    let peer = served?;
    if peer != me {
        return Err(format!("peer {peer} != client {me}"));
    }
    match TcpListener::bind("127.0.0.1:30100") {
        Ok(_) => return Err("a second bind of 30100 succeeded".into()),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
        Err(e) => return Err(format!("second bind: {e} (want in use)")),
    }
    drop(l);
    // Closed: the port is free again.
    TcpListener::bind("127.0.0.1:30100").map_err(|e| format!("rebind after close: {e}"))?;
    Ok(format!(
        "0.0.0.0:30100 reached via 127.0.0.1 from {me}; in use while bound, free after"
    ))
}

fn ipv6() -> Result<String, String> {
    let l = TcpListener::bind("[::1]:0").map_err(|e| format!("bind [::1]: {e}"))?;
    let addr = l.local_addr().map_err(|e| e.to_string())?;
    let t = std::thread::spawn(move || echo_once(&l));
    let me = ping(addr)?;
    let peer = t.join().map_err(|_| "thread".to_string())??;
    if peer.ip() != IpAddr::V6(Ipv6Addr::LOCALHOST) || peer != me {
        return Err(format!("peer {peer}, client {me}"));
    }
    Ok(format!("{addr} <- {peer}"))
}

fn udp() -> Result<String, String> {
    let r = UdpSocket::bind("0.0.0.0:14550").map_err(|e| format!("bind 0.0.0.0:14550: {e}"))?;
    r.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let s = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("bind sender: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    s.send_to(b"mav", "127.0.0.1:14550")
        .map_err(|e| format!("send_to: {e}"))?;
    let mut b = [0u8; 16];
    let (n, from) = r.recv_from(&mut b).map_err(|e| format!("recv_from: {e}"))?;
    let me = s.local_addr().map_err(|e| e.to_string())?;
    if &b[..n] != b"mav" || from.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) || from.port() != me.port()
    {
        return Err(format!("got {:?} from {from}, sender {me}", &b[..n]));
    }
    // Reply to the address read back.
    r.send_to(b"ack", from).map_err(|e| format!("reply: {e}"))?;
    let (n, back) = s
        .recv_from(&mut b)
        .map_err(|e| format!("recv reply: {e}"))?;
    if &b[..n] != b"ack" || back.port() != 14550 {
        return Err(format!("reply {:?} from {back}", &b[..n]));
    }
    // Nowhere: dropped, as on a network with no peers; never an error.
    s.send_to(b"x", "127.0.0.1:9")
        .map_err(|e| format!("send to a closed port: {e}"))?;
    s.send_to(b"x", "8.8.8.8:53")
        .map_err(|e| format!("send outside: {e}"))?;
    Ok(format!(
        "{me} -> 0.0.0.0:14550 seen from {from}; reply from {back}; closed port and outside dropped"
    ))
}

fn outside_refused() -> Result<String, String> {
    match TcpStream::connect_timeout(&"1.1.1.1:80".parse().unwrap(), Duration::from_secs(5)) {
        Ok(_) => Err("connected to 1.1.1.1:80 from inside the environment".into()),
        Err(e) => Ok(format!("1.1.1.1:80: {e}")),
    }
}

fn closed_port_refused() -> Result<String, String> {
    match TcpStream::connect_timeout(&"127.0.0.1:1".parse().unwrap(), Duration::from_secs(5)) {
        Ok(_) => Err("connected to 127.0.0.1:1".into()),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            Ok("127.0.0.1:1 refused".into())
        }
        Err(e) => Err(format!("127.0.0.1:1: {e} (want refused)")),
    }
}

fn options() -> Result<String, String> {
    let l = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let s = TcpStream::connect(l.local_addr().map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    s.set_nodelay(true)
        .map_err(|e| format!("TCP_NODELAY: {e}"))?;
    s.nodelay().map_err(|e| format!("get TCP_NODELAY: {e}"))?;
    s.set_ttl(64).map_err(|e| format!("IP_TTL: {e}"))?;
    let u = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    u.set_broadcast(true)
        .map_err(|e| format!("SO_BROADCAST: {e}"))?;
    u.join_multicast_v4(&Ipv4Addr::new(239, 12, 255, 254), &Ipv4Addr::UNSPECIFIED)
        .map_err(|e| format!("IP_ADD_MEMBERSHIP: {e}"))?;
    Ok("TCP_NODELAY, IP_TTL, SO_BROADCAST, IP_ADD_MEMBERSHIP accepted".into())
}

/// An address of this environment: loopback, or the virtual network adapter's (192.0.2.2 and its
/// link-local fe80::76:6dff:fe6d:2), which the environment's own name resolves to
/// when the adapter is shown, as a Windows machine's name resolves to its adapters' addresses.
fn own_address(ip: IpAddr) -> bool {
    const VIRTUAL_V6: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0x76, 0x6dff, 0xfe6d, 2);
    ip.is_loopback()
        || ip == IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2))
        || ip == IpAddr::V6(VIRTUAL_V6)
}

fn own_name() -> Result<String, String> {
    let host = host_name()?;
    let (ip, canon) = resolve_canon(&host)?;
    if !own_address(IpAddr::V4(ip)) || !canon.eq_ignore_ascii_case(&host) {
        return Err(format!("{host} -> {ip} canon {canon:?}"));
    }
    let all: Vec<SocketAddr> = (host.as_str(), 0)
        .to_socket_addrs()
        .map_err(|e| format!("{host}: {e}"))?
        .collect();
    if all.is_empty() || !all.iter().all(|a| own_address(a.ip())) {
        return Err(format!("{host} -> {all:?}"));
    }
    let lh: Vec<SocketAddr> = ("localhost", 0)
        .to_socket_addrs()
        .map_err(|e| format!("localhost: {e}"))?
        .collect();
    if !lh.iter().any(|a| a.ip().is_loopback()) {
        return Err(format!("localhost -> {lh:?}"));
    }
    // A server reached through the resolved own name (.NET Remoting's pattern).
    let l = TcpListener::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    let port = l.local_addr().map_err(|e| e.to_string())?.port();
    let t = std::thread::spawn(move || echo_once(&l));
    ping(SocketAddr::new(IpAddr::V4(ip), port))?;
    t.join().map_err(|_| "thread".to_string())??;
    Ok(format!(
        "{host} -> {ip} (canon {canon}), all {all:?}, server reached through it"
    ))
}

pub fn run(out: &str) -> i32 {
    let mut r = Report {
        lines: vec![],
        failed: false,
    };
    r.check("tcp-cross-process", cross_process());
    r.check("tcp-fixed-port", fixed_port());
    r.check("tcp-ipv6", ipv6());
    r.check("tcp-closed-port", closed_port_refused());
    r.check("tcp-outside", outside_refused());
    r.check("udp", udp());
    r.check("options", options());
    r.check("own-name", own_name());
    let _ = std::fs::write(out, r.lines.join("\r\n") + "\r\n");
    i32::from(r.failed)
}

pub fn client(port: &str) -> i32 {
    let Ok(port) = port.parse::<u16>() else {
        return 2;
    };
    match ping(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)) {
        Ok(me) => {
            println!("{me}");
            0
        }
        Err(e) => {
            println!("{e}");
            1
        }
    }
}

pub fn serve(port: &str, ms: &str) -> i32 {
    let (Ok(port), Ok(ms)) = (port.parse::<u16>(), ms.parse::<u64>()) else {
        return 2;
    };
    let l = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            println!("bind: {e}");
            return 1;
        }
    };
    println!("listening on 127.0.0.1:{port}");
    l.set_nonblocking(true).ok();
    let end = std::time::Instant::now() + Duration::from_millis(ms);
    while std::time::Instant::now() < end {
        match l.accept() {
            Ok((mut c, peer)) => {
                c.set_nonblocking(false).ok();
                c.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let mut b = [0u8; 4];
                if c.read_exact(&mut b).is_ok() {
                    let _ = c.write_all(b"pong");
                }
                println!("served {peer}");
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    0
}

pub fn connect(port: &str) -> i32 {
    let Ok(port) = port.parse::<u16>() else {
        return 2;
    };
    match ping(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)) {
        Ok(_) => {
            println!("connected");
            0
        }
        Err(e) => {
            println!("refused {e}");
            3
        }
    }
}
