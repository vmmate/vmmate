// SPDX-License-Identifier: LGPL-2.1-or-later
//! The resolver configuration: /etc/resolv.conf parsed as res_init parses it (glibc's
//! res_init.c; on macOS libresolv's res_init reads configd's primary resolver through the private
//! dns_configuration_copy() and falls back to this file, which configd writes from that same
//! primary resolver: res_init.c __res_vinit, __res_vinit_from_dns), into an immutable snapshot.
//! The host name gives the default domain on Linux only (the macOS configd path has none). The snapshot is re-read when the file's identity, size or mtime changes;
//! readers clone an `Arc` under a read lock held for nanoseconds and never across I/O, so no
//! resolver state is shared between threads beyond that read-only value.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV6};
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// MAXNS: res_init keeps the first three name servers
pub const MAX_SERVERS: usize = 3;
/// MAXDNSRCH: the search list entries Wine reports (`_res.dnsrch`)
pub const MAX_SEARCH: usize = 6;
/// RES_TIMEOUT and RES_MAXRETRANS
pub const DEFAULT_TIMEOUT: u32 = 5;
pub const MAX_TIMEOUT: u32 = 30;
/// RES_DFLRETRY and RES_MAXRETRY
pub const DEFAULT_ATTEMPTS: u32 = 2;
pub const MAX_ATTEMPTS: u32 = 5;
/// The most of the file we read: resolv.conf is a few hundred bytes
pub const MAX_FILE: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conf {
    /// at most MAX_SERVERS, port 53; 127.0.0.1 when the file names none (res_init's default)
    pub servers: Vec<SocketAddr>,
    /// at most MAX_SEARCH domains, each as written
    pub search: Vec<String>,
    /// `options timeout:` in seconds, at least 1
    pub timeout: u32,
    /// `options attempts:`, at least 1
    pub attempts: u32,
}

impl Conf {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(u64::from(self.timeout))
    }
}

/// Parses resolv.conf text. `hostname` supplies the default domain (its part after the first
/// dot) when no `domain` or `search` line does, as res_init does.
pub fn parse(text: &[u8], hostname: Option<&str>) -> Conf {
    let mut servers = Vec::new();
    let mut search: Option<Vec<String>> = None;
    let mut timeout = DEFAULT_TIMEOUT;
    let mut attempts = DEFAULT_ATTEMPTS;
    for line in text.split(|&b| b == b'\n') {
        let line = String::from_utf8_lossy(line);
        if line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        let mut words = line.split_ascii_whitespace();
        match words.next() {
            Some("nameserver") => {
                if servers.len() < MAX_SERVERS
                    && let Some(sa) = words.next().and_then(parse_server)
                {
                    servers.push(sa);
                }
            }
            Some("domain") => {
                if let Some(d) = words.next() {
                    search = Some(domain_search(d));
                }
            }
            Some("search") => {
                let list: Vec<String> = words.take(MAX_SEARCH).map(str::to_owned).collect();
                if !list.is_empty() {
                    search = Some(list);
                }
            }
            Some("options") => {
                for w in words {
                    if let Some(v) = w
                        .strip_prefix("timeout:")
                        .and_then(|v| v.parse::<u32>().ok())
                    {
                        timeout = v.clamp(1, MAX_TIMEOUT);
                    } else if let Some(v) = w
                        .strip_prefix("attempts:")
                        .and_then(|v| v.parse::<u32>().ok())
                    {
                        attempts = v.clamp(1, MAX_ATTEMPTS);
                    }
                }
            }
            _ => {}
        }
    }
    if servers.is_empty() {
        servers.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 53));
    }
    let search = search.unwrap_or_else(|| {
        if cfg!(target_os = "macos") {
            return Vec::new();
        }
        hostname
            .and_then(|h| h.split_once('.'))
            .map(|(_, d)| d)
            .filter(|d| !d.is_empty())
            .map(|d| vec![d.to_owned()])
            .unwrap_or_default()
    });
    Conf {
        servers,
        search,
        timeout,
        attempts,
    }
}

/// The search list a `domain` line gives: the domain alone (glibc), or on macOS the domain and its
/// parents of at least two labels, at most three entries (libresolv res_init.c's LOCALDOMAINPARTS
/// and MAXDFLSRCH, as its configd path builds it)
fn domain_search(d: &str) -> Vec<String> {
    let d = d.trim_end_matches('.');
    if d.is_empty() {
        return Vec::new();
    }
    let mut v = vec![d.to_owned()];
    if cfg!(target_os = "macos") {
        let mut rest = d;
        while v.len() < 3
            && let Some((_, parent)) = rest.split_once('.')
            && parent.contains('.')
        {
            v.push(parent.to_owned());
            rest = parent;
        }
    }
    v
}

/// A server as res_init takes it, port 53: IPv4 dotted quad, or IPv6 with an optional `%scope`
/// (an interface name through if_nametoindex, else a number), kept as the address's scope id so a
/// link-local server (`fe80::1%en0`, a router-advertised resolver) can be reached
fn parse_server(w: &str) -> Option<SocketAddr> {
    let (a, scope) = w.split_once('%').map_or((w, None), |(a, s)| (a, Some(s)));
    match a.parse::<IpAddr>().ok()? {
        IpAddr::V4(v4) => scope.is_none().then(|| SocketAddr::new(IpAddr::V4(v4), 53)),
        IpAddr::V6(v6) => Some(SocketAddr::V6(SocketAddrV6::new(
            v6,
            53,
            0,
            scope.map_or(0, scope_id),
        ))),
    }
}

fn scope_id(s: &str) -> u32 {
    let by_name = std::ffi::CString::new(s).map_or(0, |c| {
        // SAFETY: a NUL-terminated interface name
        unsafe { libc::if_nametoindex(c.as_ptr()) }
    });
    if by_name != 0 {
        by_name
    } else {
        s.parse().unwrap_or(0)
    }
}

/// The file's identity: a change in any part makes the next reader parse it again
type Key = Option<(u64, u64, u64, i64, i64)>;

fn key(path: &str) -> Key {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
}

fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: a writable buffer of the given length
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

fn load(path: &str) -> Conf {
    use std::io::Read;
    let mut text = Vec::new();
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.take(MAX_FILE).read_to_end(&mut text);
    }
    parse(&text, hostname().as_deref())
}

/// The snapshot of one file, refreshed on change
pub struct Cache {
    path: String,
    cur: RwLock<Option<(Key, Arc<Conf>)>>,
}

impl Cache {
    pub const fn new(path: String) -> Self {
        Cache {
            path,
            cur: RwLock::new(None),
        }
    }

    pub fn get(&self) -> Arc<Conf> {
        let k = key(&self.path);
        if let Ok(g) = self.cur.read()
            && let Some((ck, c)) = g.as_ref()
            && *ck == k
        {
            return c.clone();
        }
        let c = Arc::new(load(&self.path));
        if let Ok(mut g) = self.cur.write() {
            *g = Some((k, c.clone()));
        }
        c
    }
}

/// The resolver file: /etc/resolv.conf. VMMATE_DNSAPI_RESOLV_CONF overrides it only in a build with
/// the `test-overrides` feature (a guest sets its children's environment).
pub fn resolver_path() -> String {
    #[cfg(feature = "test-overrides")]
    if let Ok(p) = std::env::var("VMMATE_DNSAPI_RESOLV_CONF") {
        return p;
    }
    "/etc/resolv.conf".into()
}

/// The process's configuration
pub fn current() -> Arc<Conf> {
    static C: std::sync::OnceLock<Cache> = std::sync::OnceLock::new();
    C.get_or_init(|| Cache::new(resolver_path())).get()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_like_res_init() {
        let c = parse(
            b"# comment\n; other\nnameserver 10.0.0.1\nnameserver fe80::1%9\nnameserver bogus\n\
              nameserver 10.0.0.2\nnameserver 10.0.0.3\nsearch a.example b.example\n\
              options ndots:2 timeout:3 attempts:9\n",
            Some("host.local.lan"),
        );
        assert_eq!(c.servers.len(), 3);
        assert_eq!(c.servers[0], "10.0.0.1:53".parse().unwrap());
        assert_eq!(c.servers[1], "[fe80::1%9]:53".parse().unwrap());
        assert_eq!(c.servers[2], "10.0.0.2:53".parse().unwrap());
        assert_eq!(c.search, ["a.example", "b.example"]);
        assert_eq!((c.timeout, c.attempts), (3, MAX_ATTEMPTS));
    }

    #[test]
    fn link_local_servers_keep_their_scope() {
        let lo = if cfg!(target_os = "macos") {
            "lo0"
        } else {
            "lo"
        };
        // SAFETY: a NUL-terminated interface name
        let idx = unsafe { libc::if_nametoindex(std::ffi::CString::new(lo).unwrap().as_ptr()) };
        assert_ne!(idx, 0);
        let c = parse(
            format!(
                "nameserver fe80::53%{lo}\nnameserver fe80::54%no-such-if\nnameserver 10.0.0.1%3\n"
            )
            .as_bytes(),
            None,
        );
        let SocketAddr::V6(v6) = c.servers[0] else {
            panic!("{:?}", c.servers)
        };
        assert_eq!((v6.scope_id(), v6.port()), (idx, 53));
        let SocketAddr::V6(v6) = c.servers[1] else {
            panic!("{:?}", c.servers)
        };
        assert_eq!(v6.scope_id(), 0);
        assert_eq!(c.servers.len(), 2, "an IPv4 address takes no scope");
    }

    #[test]
    fn last_domain_or_search_wins_and_defaults_apply() {
        let c = parse(b"search a b\ndomain c\n", None);
        assert_eq!(c.search, ["c"]);
        let c = parse(b"domain a.b.corp.example.\n", None);
        if cfg!(target_os = "macos") {
            assert_eq!(
                c.search,
                ["a.b.corp.example", "b.corp.example", "corp.example"]
            );
        } else {
            assert_eq!(c.search, ["a.b.corp.example"]);
        }
        let c = parse(b"domain c\nsearch a b c d e f g h\n", None);
        assert_eq!(c.search.len(), MAX_SEARCH);
        let c = parse(b"", Some("mac.corp.example"));
        assert_eq!(c.servers, ["127.0.0.1:53".parse().unwrap()]);
        let derived: &[&str] = if cfg!(target_os = "macos") {
            &[]
        } else {
            &["corp.example"]
        };
        assert_eq!(c.search, derived);
        assert_eq!((c.timeout, c.attempts), (DEFAULT_TIMEOUT, DEFAULT_ATTEMPTS));
        assert!(parse(b"", Some("plainhost")).search.is_empty());
        assert_eq!(parse(b"options timeout:0\n", None).timeout, 1);
        assert_eq!(
            parse(b"\xff\xfe nameserver\nnameserver 1.2.3.4\n", None).servers[0],
            "1.2.3.4:53".parse().unwrap()
        );
    }

    #[test]
    fn cache_rereads_a_changed_file() {
        let dir = std::env::temp_dir().join(format!("vmmate-dnsapi-conf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("resolv.conf");
        std::fs::write(&p, "nameserver 10.1.1.1\n").unwrap();
        let cache = Cache::new(p.to_string_lossy().into_owned());
        let a = cache.get();
        assert_eq!(a.servers[0], "10.1.1.1:53".parse().unwrap());
        assert!(
            Arc::ptr_eq(&a, &cache.get()),
            "an unchanged file is not parsed again"
        );
        std::fs::write(&p, "nameserver 10.2.2.2\nnameserver 10.3.3.3\n").unwrap();
        assert_eq!(cache.get().servers.len(), 2);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(cache.get().servers, ["127.0.0.1:53".parse().unwrap()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
