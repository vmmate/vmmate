//! Network egress for environments, through a broker process per environment
//! (`vmmate __egress-proxy`), in one of two modes:
//!
//! - `internet` (docs/designs/network.md): the app gets the
//!   internet like a Mac app (TCP, UDP, DNS, IPv6), never the LAN, this Mac or its loopback
//!   services unless granted, with switches and a log per environment and app (`net.rs`).
//! - `steam` (docs/designs/steam.md): TCP to Valve's hosts
//!   only, relayed after the first bytes name an allowlisted host (below).
//!
//! The rest of this comment describes the Steam mode; the protocol both share is in `wire.rs`.
//!
//! The sandbox profile is the same for every environment and denies every IP connect. An
//! environment created with `egress: "steam"` additionally gets `VMMATE_EGRESS=<socket>` in
//! its processes' environment. Engine patches 0038 (wineserver connect) and 0039 (ws2_32 name
//! lookups) then ask this proxy, over a Unix socket in the environment's wineserver directory
//! (the only Unix sockets the profile allows), to resolve names and to make connections:
//!
//! - `R <name>\n` -> `OK <ipv4> [<ipv4>...]\n` only for allowlisted names (Valve's Steam
//!   hosts); the addresses given out are remembered per proxy.
//! - `C <ipv4> <port>\n` -> `OK\n` plus a connected TCP socket (SCM_RIGHTS) only for an
//!   address this proxy resolved for an allowlisted name and an allowed port; anything else
//!   `NO\n`. The socket handed in is one end of a loopback pair the proxy relays; before
//!   anything reaches Valve, the first bytes must name an allowlisted host (TLS SNI, or the
//!   HTTP Host header), or the port must be a Steam CM port.
//!
//! Every lookup and connection (host, address, port, bytes each way, start, duration,
//! verdict) is appended as one JSON line to the proxy's log. The proxy runs outside the
//! sandbox as the controller's own binary (`vmmate __egress-proxy`); no environment
//! without `egress` ever gets the variable, and without the variable the patched engine
//! behaves exactly as before (and the sandbox denies IP anyway).

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{
    Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs,
};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub mod addr;
pub mod dnssd;
pub mod net;
pub mod wire;

/// Environment variable naming the proxy socket to the engine (patches 0038/0039).
pub const ENV: &str = "VMMATE_EGRESS";
/// The argument that makes the VMMate binary an egress proxy (not for users).
pub const PROXY_ARG: &str = "__egress-proxy";
/// The proxy socket's name inside the environment's wineserver directory.
pub const SOCKET_NAME: &str = "vmmate-egress";

/// Hosts the Steam client needs (suffix match on DNS labels: `x.steampowered.com` and
/// `steampowered.com` both match `steampowered.com`). Valve's own domains plus the exact
/// CDN names Steam uses on Akamai; derived from the client's observed lookups (run logs) and
/// Valve's published network list. Nothing generic (no `akamaihd.net`, no IP ranges).
pub const STEAM_HOSTS: &[&str] = &[
    "steampowered.com",
    "steamcommunity.com",
    "steamcontent.com",
    "steamstatic.com",
    "steamserver.net",
    "steamusercontent.com",
    "steam-chat.com",
    "steamgames.com",
    "valvesoftware.com",
    // Valve's connectivity check (Steam asks it before deciding it is online).
    "steamconnecttest.com",
    "steamcdn-a.akamaihd.net",
    "steamcommunity-a.akamaihd.net",
    "steamstore-a.akamaihd.net",
    "steamuserimages-a.akamaihd.net",
    "steampipe.akamaized.net",
];

/// Ports the Steam client connects to: HTTP, HTTPS (websocket CMs, web API, CDN) and the
/// TCP CM range.
pub fn steam_port_allowed(port: u16) -> bool {
    port == 80 || port == 443 || (27015..=27050).contains(&port)
}

/// True for raw (neither TLS nor HTTP) traffic: only the Steam CM protocol, on CM ports.
fn raw_port_allowed(port: u16) -> bool {
    (27015..=27050).contains(&port)
}

/// Hosts of the other launchers' vendor modes (launcher test environments
/// may reach their vendor's hosts for the bootstrap download, updates and the sign-in screen; no
/// sign-in, no account, no purchases). Same rules as [`STEAM_HOSTS`]: the vendor's own domains
/// plus exact CDN names it uses, nothing generic. Grown only from the vendor's own lookups in a
/// run's egress log (`dns_refused` events), never from third parties (analytics, ads, OCSP).
/// Exception: `js.datadome.co` in [`BATTLENET_HOSTS`], Battle.net's anti-bot provider loaded by
/// Blizzard's own login pages (decided 2026-11-08, Battle.net mode only).
pub const EPIC_HOSTS: &[&str] = &[
    "epicgames.com",
    "epicgames.net",
    "epicgames.dev",
    "unrealengine.com",
    "epicgamescdn.com",
    "epicgames-download1.akamaized.net",
    "egdownload.fastly-edge.com",
    // Epic's sign-in CAPTCHA (hCaptcha): the login page's js.hcaptcha.com was dns_refused and the
    // page showed "Failed to initialize CAPTCHA" (11-05); hCaptcha serves its widget from its own
    // domain's hosts (decided 2026-11-05: Epic's CAPTCHA host is allowed).
    "hcaptcha.com",
];
pub const ROCKSTAR_HOSTS: &[&str] = &[
    "rockstargames.com",
    "take2games.com",
    "gamedownloads-rockstargames-com.akamaized.net",
    // the Social Club sign-in page's static assets (the page paints nearly empty without them):
    // 72 dns_refused events across all 18 Rockstar egress logs; Rockstar only, exact
    // host (decided 2026-11-05; not cdn.cookielaw.org, Google or Sentry hosts)
    "s.rsg.sc",
    // the Social Club sign-in's reCAPTCHA: with s.rsg.sc allowed the page renders but its CAPTCHA
    // does not load, recaptcha.net refused 12 times in a proof run (decided
    // 2026-11-05; the same host GOG has; not www.gstatic.com, other Google hosts or Sentry)
    "recaptcha.net",
];
pub const EA_HOSTS: &[&str] = &[
    "ea.com",
    "origin.com",
    "origin-a.akamaihd.net",
    "eaassets-a.akamaihd.net",
    "eaaccounts.akamaized.net",
];
pub const BATTLENET_HOSTS: &[&str] = &[
    "battle.net",
    "blizzard.com",
    "blzstatic.cn",
    // Blizzard's account-page assets (the login page's CSS and scripts; without it the page is
    // raw HTML saying cookies are disabled): refused 14 times in battlenet:default on
    // 2026-11-05, Battle.net only (tests/compat/launchers.json)
    "bnetaccount.akamaized.net",
    // Blizzard's account-page asset CDNs (sign-up and login pages): refused during the sign-up session in
    // env 99cca08744868014 on 2026-11-08 (forge x6, baseui x5, contentstack x1); decided 11-08
    "forge.akamaized.net",
    "baseui.akamaized.net",
    "blz-contentstack-assets.akamaized.net",
    // the signed-in client's store and profile images (refused after login, 2026-11-08: contentstack
    // images x71, bnetcmsus x4, blzprofile x2); decided 11-08
    "blz-contentstack-images.akamaized.net",
    "bnetcmsus-a.akamaihd.net",
    "blzprofile.akamaized.net",
    // DataDome bot protection, loaded by Blizzard's own login pages: refused x2 (12:06, 12:11) before the
    // login was rejected (UAuth errorCode=1310, BLZBNTBNA000003E8); Battle.net mode only, decided 11-08
    "js.datadome.co",
];
pub const GOG_HOSTS: &[&str] = &[
    "gog.com",
    "gog-statics.com",
    "gogalaxy.com",
    // GOG GALAXY's "Sign in with Steam" (decided 2026-11-05: Steam sign-in allowed for GOG):
    // Steam OpenID and Steam's web login on steamcommunity.com, its login API on steampowered.com
    // (login.steampowered.com, api.steampowered.com) and the page's static files. GOG only.
    "steamcommunity.com",
    "steampowered.com",
    "steamstatic.com",
    "steamcommunity-a.akamaihd.net",
    "steamstore-a.akamaihd.net",
    // GOG's embedded email login and sign-up load reCAPTCHA from recaptcha.net (www.recaptcha.net was
    // dns_refused in the 11-05 sign-in session): a vendor-required login dependency, GOG only (the
    // decision of 2026-11-05).
    "recaptcha.net",
    // the reCAPTCHA widget's script, loaded by recaptcha.net's api.js (www.gstatic.com dns_refused at the
    // sign-up submit, 11-05; our decision: only if the widget refuses without it). Exact host.
    "www.gstatic.com",
];

/// The only titles whose test runs may reach [`DENUVO_HOSTS`] besides Steam's (decision
/// D1, 2026-11-05, v1 release plan R1): their Steam environment needs Denuvo's activation
/// servers. Every other title stays Valve-only.
pub const DENUVO_TEST_TITLES: &[&str] = &["wukong-bench", "stellarblade-demo"];
/// Denuvo's activation hosts per [`DENUVO_TEST_TITLES`] title, taken only from the `dns_refused`
/// events of a blocked run of that title (never guessed); each host is reviewed before it is
/// added. A title reaches only its own hosts. Never part of [`STEAM_HOSTS`] or any release default.
pub const DENUVO_HOSTS: &[(&str, &[&str])] = &[
    // Black Myth: Wukong Benchmark Tool (Steam 3132990, build 15365379): the three names its Denuvo
    // dialog ("The server is not reachable") was refused, 10 lookups each, in env ef08c048d5d33125 on
    // 2026-11-17 11:37 (STEAM-WUKONG); confirmed the same day.
    (
        "wukong-bench",
        &[
            "srv01.codefusion.technology",
            "srv02.codefusion.technology",
            "srv03.antitamper.net",
        ],
    ),
    // no blocked run yet
    ("stellarblade-demo", &[]),
];
/// Game Science's own SDK hosts per [`DENUVO_TEST_TITLES`] title, reached by the same opt-in as
/// [`DENUVO_HOSTS`] and only by that title. Taken from the `dns_refused` events of a blocked run and
/// reviewed before they are added. Never part of [`STEAM_HOSTS`] or any release default.
pub const GAMESCI_HOSTS: &[(&str, &[&str])] = &[
    // Black Myth: Wukong Benchmark Tool: refused right before its own "An issue occurred while
    // running the game" modal on the Initial Setup screen (env 968a319538fe2db4, 2026-11-18 09:40);
    // decided 2026-11-18.
    (
        "wukong-bench",
        &[
            "gssdk1.heishenhua.com",
            "gssdk2.heishenhua.com",
            "st2.heishenhua.com",
            "gssdk2.gamesci.com.cn",
            "st2.gamesci.com.cn",
        ],
    ),
];
/// Certificate revocation servers (OCSP responders and CRL distribution points) of the CAs behind the
/// launcher vendors' certificates. An app's revocation check
/// (WinHTTP with revocation on, CryptoAPI chain building) found these refused in every allowlisted
/// environment and failed the chain as "revocation offline" (probe: CRYPT_E_REVOCATION_OFFLINE,
/// WinHTTP error 12157), where `network internet` passes. Every allowlist mode reaches them by exact
/// name and only as plaintext HTTP on port 80 ([`run_verdict`]); never TLS, another port or raw traffic.
/// Read from the OCSP and CRL URIs of the vendors' own certificate chains (store.steampowered.com,
/// store.epicgames.com, www.gog.com, www.ea.com, www.rockstargames.com, www.ubisoft.com, us.battle.net,
/// gssdk2.heishenhua.com) and from the lookups refused in blocked runs. CA issuer downloads
/// (cacerts, crt, i.*) are not here. A new CA or intermediate needs its own line.
pub const REVOCATION_HOSTS: &[&str] = &[
    "ocsp.digicert.com",
    "crl3.digicert.com",
    "crl4.digicert.com",
    "ocsp.digicert.cn",
    "crl.digicert.cn",
    "x1.c.lencr.org",
    "x2.c.lencr.org",
    "yr.c.lencr.org",
    "yr1.c.lencr.org",
    "yr2.c.lencr.org",
    "ye.c.lencr.org",
    "ye1.c.lencr.org",
    "ye2.c.lencr.org",
    "c.pki.goog",
    "ocsp.rootca1.amazontrust.com",
    "ocsp.rootg2.amazontrust.com",
    "ocsp.r2m01.amazontrust.com",
    "ocsp.r2m04.amazontrust.com",
    "crl.rootca1.amazontrust.com",
    "crl.rootg2.amazontrust.com",
    "crl.r2m01.amazontrust.com",
    "crl.r2m04.amazontrust.com",
];
/// The kill switch for [`REVOCATION_HOSTS`] (default on): `0` in the controller keeps every
/// allowlist mode's proxy off the revocation servers; a broker started in the other
/// state is stopped by the next launch ([`REVOCATION_OFF_FILE`]).
pub const REVOCATION_ENV: &str = "VMMATE_REVOCATION_HOSTS";
/// Whether [`REVOCATION_ENV`] leaves [`REVOCATION_HOSTS`] on in this controller.
pub fn revocation_switch() -> bool {
    std::env::var(REVOCATION_ENV).ok().as_deref() != Some("0")
}
/// Beside a running allowlist broker's log while it serves without [`REVOCATION_HOSTS`].
const REVOCATION_OFF_FILE: &str = "proxy.revocation-off";
/// The revocation servers a proxy in `mode` reaches: none in the internet mode (it has no
/// list) or with the switch off.
fn revocation_list(mode: Mode, on: bool) -> &'static [&'static str] {
    if on && mode != Mode::Internet {
        REVOCATION_HOSTS
    } else {
        &[]
    }
}
/// The most names the proxy keeps per address it handed out (the most recent ones).
const NAMES_PER_ADDRESS: usize = 8;
/// The per-run test switch: an `env_create` with `egress_test_title` is refused unless it is `1`,
/// and every launch passes the environment's title to its proxy only while it is `1`.
pub const DENUVO_TEST_ENV: &str = "VMMATE_EGRESS_DENUVO_TEST";
/// Whether [`DENUVO_TEST_ENV`] is on in this controller.
pub fn denuvo_test_switch() -> bool {
    std::env::var(DENUVO_TEST_ENV).is_ok_and(|v| v == "1")
}
/// The test title a running broker started with, beside its log (absent: none).
const TEST_TITLE_FILE: &str = "proxy.test-title";

/// Append one controller-side event to an environment's egress log (the proxy appends its own
/// lines the same way, one write each).
pub fn log_event(log: &Path, v: Value) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
    {
        let _ = f.write_all(format!("{v}\n").as_bytes());
    }
}

/// The extra hosts a test run of `title` reaches in `mode`: the title's own [`DENUVO_HOSTS`] and
/// [`GAMESCI_HOSTS`] for a Steam environment of a [`DENUVO_TEST_TITLES`] title with the switch on,
/// else none (None).
pub fn test_hosts(mode: Mode, title: &str, switch: bool) -> Option<Vec<&'static str>> {
    if mode != Mode::Steam || !switch || !DENUVO_TEST_TITLES.contains(&title) {
        return None;
    }
    DENUVO_HOSTS
        .iter()
        .find(|(t, _)| *t == title)
        .map(|(_, denuvo)| {
            let gamesci = GAMESCI_HOSTS
                .iter()
                .filter(|(t, _)| *t == title)
                .flat_map(|(_, h)| h.iter());
            denuvo.iter().chain(gamesci).copied().collect()
        })
}
pub const UBISOFT_HOSTS: &[&str] = &["ubi.com", "ubisoft.com", "ubisoftconnect.com"];

/// Third-party hosts some vendor lists carry for their login pages (CAPTCHA, bot protection):
/// they serve the whole web, so they are no store's sign-in host.
const SHARED_LOGIN_HOSTS: &[&str] = &[
    "hcaptcha.com",
    "recaptcha.net",
    "www.gstatic.com",
    "js.datadome.co",
];

/// The stores' sign-in and auth hosts: every allowlist mode's vendor hosts, without
/// [`SHARED_LOGIN_HOSTS`]. An internet-mode environment on a data root that may not hold account
/// data reaches none of them (`net::Policy::deny_hosts`).
pub fn store_signin_hosts() -> Vec<String> {
    let mut v: Vec<String> = [
        STEAM_HOSTS,
        EPIC_HOSTS,
        ROCKSTAR_HOSTS,
        EA_HOSTS,
        BATTLENET_HOSTS,
        GOG_HOSTS,
        UBISOFT_HOSTS,
    ]
    .concat()
    .into_iter()
    .filter(|h| !SHARED_LOGIN_HOSTS.contains(h))
    .map(str::to_string)
    .collect();
    v.sort();
    v.dedup();
    v
}

/// Blizzard's own IPv4 prefixes, which its game servers are reached on by address (no name
/// lookup through the proxy): Hearthstone's game server 5.42.177.183:1119 was refused
/// "address not resolved through the proxy for an allowlisted host" right after a good login
/// (GLOBAL_ERROR_NETWORK_NO_GAME_SERVER, env 48b307bccf7f09b4, 2026-11-09). Source: RIPEstat
/// announced-prefixes for AS57976 ("BLIZZARD Blizzard Entertainment, Inc"), fetched
/// 2026-11-09 and collapsed; Blizzard's other ASes (AS32163 BLIZZARD, AS55497 BLIZZARD-AP)
/// announced none. RIPE whois: 5.42.176.0-5.42.191.255 netname BLIZZARD, route 5.42.160.0/19
/// origin AS57976. Decided (option 1): Blizzard's registered prefixes are vendor hosts
/// under the launcher-internet rule. Refresh by the same query; never widen by hand.
pub const BLIZZARD_GAME_V4: &[([u8; 4], u8)] = &[
    ([5, 42, 160, 0], 20),
    ([5, 42, 176, 0], 22),
    ([24, 105, 0, 0], 22),
    ([24, 105, 16, 0], 22),
    ([24, 105, 25, 0], 24),
    ([24, 105, 27, 0], 24),
    ([24, 105, 28, 0], 22),
    ([24, 105, 40, 0], 21),
    ([24, 105, 50, 0], 23),
    ([24, 105, 52, 0], 22),
    ([24, 105, 56, 0], 21),
    ([37, 244, 0, 0], 24),
    ([37, 244, 2, 0], 23),
    ([37, 244, 4, 0], 22),
    ([37, 244, 8, 0], 23),
    ([37, 244, 10, 0], 24),
    ([37, 244, 13, 0], 24),
    ([37, 244, 14, 0], 23),
    ([37, 244, 16, 0], 23),
    ([37, 244, 19, 0], 24),
    ([37, 244, 20, 0], 24),
    ([37, 244, 23, 0], 24),
    ([37, 244, 24, 0], 21),
    ([37, 244, 32, 0], 22),
    ([37, 244, 36, 0], 23),
    ([37, 244, 38, 0], 24),
    ([37, 244, 40, 0], 22),
    ([37, 244, 44, 0], 24),
    ([37, 244, 50, 0], 24),
    ([37, 244, 52, 0], 22),
    ([37, 244, 60, 0], 22),
    ([59, 153, 40, 0], 22),
    ([64, 224, 0, 0], 21),
    ([64, 224, 24, 0], 21),
    ([66, 40, 176, 0], 20),
    ([103, 4, 114, 0], 23),
    ([103, 198, 32, 0], 23),
    ([117, 52, 6, 0], 24),
    ([117, 52, 26, 0], 23),
    ([117, 52, 33, 0], 24),
    ([117, 52, 34, 0], 23),
    ([117, 52, 36, 0], 23),
    ([121, 254, 137, 0], 24),
    ([121, 254, 206, 0], 23),
    ([121, 254, 218, 0], 24),
    ([137, 221, 64, 0], 19),
    ([137, 221, 104, 0], 21),
    ([137, 221, 112, 0], 24),
    ([150, 116, 9, 0], 24),
    ([158, 115, 192, 0], 20),
    ([158, 115, 216, 0], 21),
    ([182, 162, 31, 0], 24),
    ([185, 60, 112, 0], 22),
    ([198, 74, 32, 0], 22),
    ([198, 74, 36, 0], 23),
    ([202, 9, 66, 0], 23),
];
/// The TCP ports Blizzard's game servers listen on (Aurora/BGS-style game service, and the
/// classic game port).
pub const BLIZZARD_GAME_PORTS: &[u16] = &[1119, 3724];
/// The switch for [`BLIZZARD_GAME_V4`] (default off): `1` in the controller lets a Battle.net
/// environment's proxy connect to those prefixes on [`BLIZZARD_GAME_PORTS`] without a name.
pub const BLIZZARD_GAME_ENV: &str = "VMMATE_EGRESS_BLIZZARD_GAME";
/// Whether [`BLIZZARD_GAME_ENV`] is on in this controller.
pub fn blizzard_game_switch() -> bool {
    switch_on(std::env::var(BLIZZARD_GAME_ENV).ok().as_deref())
}
fn switch_on(v: Option<&str>) -> bool {
    v == Some("1")
}
/// Beside a running Battle.net broker's log while it serves [`BLIZZARD_GAME_V4`].
const BLIZZARD_GAME_FILE: &str = "proxy.blizzard-game";
/// Whether a nameless connection to `ip`:`port` goes to a Blizzard game server.
pub fn blizzard_game_allowed(ip: Ipv4Addr, port: u16) -> bool {
    let a = u32::from(ip);
    BLIZZARD_GAME_PORTS.contains(&port)
        && BLIZZARD_GAME_V4.iter().any(|&(net, len)| {
            let mask = u32::MAX << (32 - u32::from(len));
            a & mask == u32::from(Ipv4Addr::from(net)) & mask
        })
}

/// An egress mode an environment can be created with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Steam,
    Internet,
    /// A launcher vendor's hosts only, over HTTP and HTTPS (ports 80 and 443; no raw traffic):
    /// the allowlisting proxy of the Steam mode with another list.
    Epic,
    Rockstar,
    Ea,
    Battlenet,
    Gog,
    Ubisoft,
}

/// Every allowlist mode (all but `internet`), for parse and the tools' descriptions.
pub const ALLOWLIST_MODES: &[Mode] = &[
    Mode::Steam,
    Mode::Epic,
    Mode::Rockstar,
    Mode::Ea,
    Mode::Battlenet,
    Mode::Gog,
    Mode::Ubisoft,
];

/// The engine's variable for the mode (`internet` turns on the UDP and IPv6 paths of the
/// engine's client side; engine lane patch 0001). Absent: the Steam-era behaviour.
pub const MODE_ENV: &str = "VMMATE_EGRESS_MODE";

impl Mode {
    pub fn parse(s: &str) -> Option<Self> {
        if s == "internet" {
            return Some(Mode::Internet);
        }
        ALLOWLIST_MODES.iter().copied().find(|m| m.name() == s)
    }
    pub fn name(self) -> &'static str {
        match self {
            Mode::Steam => "steam",
            Mode::Internet => "internet",
            Mode::Epic => "epic",
            Mode::Rockstar => "rockstar",
            Mode::Ea => "ea",
            Mode::Battlenet => "battlenet",
            Mode::Gog => "gog",
            Mode::Ubisoft => "ubisoft",
        }
    }
    /// Whether this mode is a launcher vendor allowlist (every mode except `internet` and
    /// `steam`). For an agent, these require the person's approval just like `internet`, scoped
    /// to that vendor only; Steam keeps its input-guard rule instead.
    pub fn is_vendor(self) -> bool {
        !matches!(self, Mode::Internet | Mode::Steam)
    }
    /// Human-readable vendor name shown in approval prompts.
    pub fn display_name(self) -> &'static str {
        match self {
            Mode::Steam => "Steam",
            Mode::Internet => "the internet",
            Mode::Epic => "Epic Games",
            Mode::Rockstar => "Rockstar Games",
            Mode::Ea => "EA",
            Mode::Battlenet => "Battle.net",
            Mode::Gog => "GOG",
            Mode::Ubisoft => "Ubisoft",
        }
    }
    /// The hosts an allowlist mode reaches (`internet`: none through this list; its broker
    /// applies the environment's network policy instead).
    pub fn hosts(self) -> &'static [&'static str] {
        match self {
            Mode::Steam => STEAM_HOSTS,
            Mode::Internet => &[],
            Mode::Epic => EPIC_HOSTS,
            Mode::Rockstar => ROCKSTAR_HOSTS,
            Mode::Ea => EA_HOSTS,
            Mode::Battlenet => BATTLENET_HOSTS,
            Mode::Gog => GOG_HOSTS,
            Mode::Ubisoft => UBISOFT_HOSTS,
        }
    }
    /// Ports an allowlist mode connects to: Steam's (with its CM range), else 80 and 443.
    pub fn port_allowed(self, port: u16) -> bool {
        match self {
            Mode::Steam => steam_port_allowed(port),
            // Battle.net's online service (BGS/Aurora at <region>.actual.battle.net) listens on 1119;
            // the client stays Offline (BLZBNTBGS80000011) without it (refused "port not allowed",
            // env 99cca08744868014, 2026-11-08). Still TLS to an allowlisted host.
            Mode::Battlenet => port == 80 || port == 443 || port == 1119,
            _ => port == 80 || port == 443,
        }
    }
}

/// [`verdict`] for `mode`: raw (neither TLS nor HTTP) traffic only in the Steam mode (its CM
/// protocol); the vendor modes speak HTTP and HTTPS only.
pub fn mode_verdict(mode: Mode, claim: &Claim, port: u16) -> std::result::Result<String, String> {
    list_verdict(mode, mode.hosts(), claim, port, "")
}

/// The only names whose addresses may take nameless TLS on 1119 in Battle.net mode: the online
/// service's regional hosts (<region>.actual.battle.net), never a shared CDN or third party.
const BATTLENET_SERVICE: &[&str] = &["actual.battle.net"];

/// How long a lookup through the proxy vouches for its address for nameless TLS on 1119 (the
/// lookup's TTL is not known here: a short cap).
const SERVICE_NAME_MAX_AGE: Duration = Duration::from_secs(5 * 60);

/// Normalised `host` if it is one of the revocation servers `rev` ([`revocation_list`]) by its
/// exact name, never a subdomain, a parent domain or a look-alike.
fn revocation_host(rev: &[&str], host: &str) -> Option<String> {
    host_allowed(rev, host).filter(|h| rev.contains(&h.as_str()))
}

/// Normalised `host` if it is one of a test run's extra hosts by its exact name, never a
/// subdomain of one (exact names are approved, not zones).
fn test_host(test: &[&str], host: &str) -> Option<String> {
    host_allowed(test, host).filter(|h| test.contains(&h.as_str()))
}

/// A connection's verdict in a run with test hosts `test` ([`test_hosts`]): the mode's own list
/// as always ([`list_verdict`], `vouch` its recent lookup), a test host only as TLS on 443
/// naming it exactly (no plaintext HTTP, no other port, no subdomain), and a
/// revocation server (`rev`, [`revocation_list`]) only as plaintext HTTP on 80 naming exactly the
/// one the address was looked up for. An address looked up for a test host or a revocation host
/// (`ip_for`, the name the proxy resolved it for) takes only that kind of connection, whatever
/// name the claim gives (no plaintext to a test host under a Valve Host header, no Valve request
/// to a CA's edge). [`relay_plan`] asks this for every name an address was looked up for.
fn run_verdict(
    mode: Mode,
    test: &[&str],
    rev: &[&str],
    claim: &Claim,
    port: u16,
    vouch: &str,
    ip_for: &str,
) -> std::result::Result<String, String> {
    let test_ip = test_host(test, ip_for).is_some() && host_allowed(mode.hosts(), ip_for).is_none();
    if test_ip && !(port == 443 && matches!(claim, Claim::Tls(_))) {
        return Err(format!(
            "address looked up for test host {ip_for}: TLS on 443 only"
        ));
    }
    let revocation_ip =
        revocation_host(rev, ip_for).is_some() && host_allowed(mode.hosts(), ip_for).is_none();
    let names_ip = |name: &str| revocation_host(rev, name).filter(|h| h == ip_for);
    if revocation_ip
        && !(port == 80 && matches!(claim, Claim::Http(name) if names_ip(name).is_some()))
    {
        return Err(format!(
            "address looked up for revocation host {ip_for}: plain HTTP on 80 naming {ip_for} only"
        ));
    }
    list_verdict(mode, mode.hosts(), claim, port, vouch).or_else(|why| match claim {
        Claim::Tls(name) if port == 443 => test_host(test, name).ok_or(why),
        Claim::Http(name) if port == 80 && revocation_ip => names_ip(name).ok_or(why),
        _ => Err(why),
    })
}

/// Whether a refused connection's log line carries `revocation`: its claim names a
/// revocation server, or every name its address was looked up for is one (a refused vendor claim
/// at an address a CA and a vendor share is not marked).
fn refused_revocation(mode: Mode, rev: &[&str], claim: Option<&Claim>, names: &[&str]) -> bool {
    let only =
        |h: &str| revocation_host(rev, h).is_some() && host_allowed(mode.hosts(), h).is_none();
    matches!(claim, Some(Claim::Http(n) | Claim::Tls(n)) if only(n))
        || (!names.is_empty() && names.iter().all(|n| only(n)))
}

/// A relayed connection's verdict: the host it reaches, the name its address was looked up for
/// that vouched for it, and whether it is a revocation connection.
#[derive(Debug, PartialEq)]
struct Plan {
    host: String,
    by: String,
    revocation: bool,
}

impl Plan {
    /// The list later plaintext requests on the connection are held to, and whether by exact
    /// name: a revocation connection takes only its own revocation server, by exact name,
    /// any other connection the mode's hosts.
    fn guard(&self, mode: Mode) -> (Vec<&str>, bool) {
        if self.revocation {
            (vec![self.host.as_str()], true)
        } else {
            (mode.hosts().to_vec(), false)
        }
    }
}

/// The verdict for a connection to an address the proxy looked up for `names` (most recent
/// first, each with whether its lookup is recent enough to vouch for nameless TLS): the first
/// name whose [`run_verdict`] takes the claim decides, so a CA and a vendor that share an edge
/// address each keep their own rules. This grants nothing the app could not get by
/// ordering its lookups, since each name alone is judged as before. Refused: the most recent
/// name's reason.
fn relay_plan(
    mode: Mode,
    test: &[&str],
    rev: &[&str],
    claim: &Claim,
    port: u16,
    names: &[(String, bool)],
) -> std::result::Result<Plan, String> {
    let none = [(String::new(), false)];
    let names = if names.is_empty() { &none[..] } else { names };
    let mut first = None;
    for (name, fresh) in names {
        let vouch = if *fresh { name.as_str() } else { "" };
        match run_verdict(mode, test, rev, claim, port, vouch, name) {
            Ok(h) => {
                let host = if h.is_empty() { name.clone() } else { h };
                let only = |h: &str| {
                    revocation_host(rev, h).is_some() && host_allowed(mode.hosts(), h).is_none()
                };
                return Ok(Plan {
                    revocation: only(&host) || only(name),
                    host,
                    by: name.clone(),
                });
            }
            Err(why) => {
                first.get_or_insert(why);
            }
        }
    }
    Err(first.unwrap_or_default())
}

/// [`mode_verdict`] against `list`.
fn list_verdict(
    mode: Mode,
    list: &[&str],
    claim: &Claim,
    port: u16,
    resolved: &str,
) -> std::result::Result<String, String> {
    if mode != Mode::Steam && matches!(claim, Claim::Raw) {
        return Err(format!("non-TLS, non-HTTP traffic to port {port}"));
    }
    // Battle.net's online service port carries TLS only: plaintext HTTP stays on 80. Its client
    // opens that TLS without a server name, so the host is the one the client's lookup for this
    // connection resolved through the proxy (`resolved`), which must be allowlisted.
    if mode == Mode::Battlenet && port == 1119 {
        return match claim {
            Claim::Tls(_) => verdict(list, claim, port),
            Claim::TlsNoName => host_allowed(list, resolved)
                .filter(|h| host_allowed(BATTLENET_SERVICE, h).is_some())
                .ok_or_else(|| {
                    format!(
                        "TLS without a server name, resolved for {resolved:?}: not Battle.net's online service"
                    )
                }),
            _ => Err(format!("non-TLS traffic to port {port}")),
        };
    }
    verdict(list, claim, port)
}

/// Normalised host name if `host` is allowed by `list` (case-insensitive, trailing dot and
/// `:port` ignored, whole labels only).
pub fn host_allowed(list: &[&str], host: &str) -> Option<String> {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty()
        || h.len() > 253
        || !h
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return None;
    }
    let under = |s: &&str| {
        h == *s
            || (h.len() > s.len() && h.ends_with(*s) && h.as_bytes()[h.len() - s.len() - 1] == b'.')
    };
    (list.iter().any(under) && !DENY_HOSTS.iter().any(under)).then_some(h)
}

/// Valve hosts refused even though their domain is allowed: crash-dump uploads (Steam sends
/// minidumps of its own processes, which can hold environment details; nothing needs them).
pub const DENY_HOSTS: &[&str] = &["crash.steampowered.com"];

/// What the first bytes of a connection say about where it goes.
#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    /// Need more bytes to decide.
    Incomplete,
    /// A TLS ClientHello naming this host (SNI).
    Tls(String),
    /// A TLS ClientHello without a server name.
    TlsNoName,
    /// An HTTP/1 request with this Host header (port stripped).
    Http(String),
    /// An HTTP/1 request without a Host header.
    HttpNoHost,
    /// Neither TLS nor HTTP.
    Raw,
}

const HTTP_METHODS: &[&[u8]] = &[
    b"GET ",
    b"POST ",
    b"HEAD ",
    b"PUT ",
    b"DELETE ",
    b"OPTIONS ",
    b"PATCH ",
    b"CONNECT ",
];

/// Classify the first bytes a client sent (at most one TLS record / one HTTP header block).
pub fn classify(buf: &[u8]) -> Claim {
    if buf.is_empty() {
        return Claim::Incomplete;
    }
    if buf[0] == 0x16 {
        return tls_claim(buf);
    }
    let maybe_http = HTTP_METHODS.iter().any(|m| {
        let n = m.len().min(buf.len());
        buf[..n] == m[..n]
    });
    if !maybe_http {
        return Claim::Raw;
    }
    if !HTTP_METHODS.iter().any(|m| buf.starts_with(m)) {
        return Claim::Incomplete;
    }
    let Some(end) = find(buf, b"\r\n\r\n") else {
        return if buf.len() >= 16 << 10 {
            Claim::HttpNoHost
        } else {
            Claim::Incomplete
        };
    };
    let head = String::from_utf8_lossy(&buf[..end]);
    for line in head.split("\r\n").skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("host")
        {
            let v = v.trim();
            let host = match v.rsplit_once(':') {
                Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => h,
                _ => v,
            };
            return Claim::Http(host.to_string());
        }
    }
    Claim::HttpNoHost
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// SNI from a TLS handshake record holding a ClientHello (RFC 8446 4.1.2, RFC 6066 3).
fn tls_claim(buf: &[u8]) -> Claim {
    if buf.len() < 5 {
        return Claim::Incomplete;
    }
    let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    if buf.len() < 5 + rec_len {
        return Claim::Incomplete;
    }
    // a TLS 1.x record (major version 3) holding a well-formed ClientHello; anything else that
    // starts with 0x16 is not TLS (never nameless TLS)
    if buf[1] != 0x03 {
        return Claim::Raw;
    }
    match client_hello_sni(&buf[5..5 + rec_len]) {
        Some(Some(name)) => Claim::Tls(name),
        Some(None) => Claim::TlsNoName,
        None => Claim::Raw,
    }
}

/// The server name of a ClientHello handshake message: `Some(None)` for a well-formed one
/// without SNI (its extensions all parsed), `None` when it is not a well-formed ClientHello.
fn client_hello_sni(hs: &[u8]) -> Option<Option<String>> {
    // handshake: type(1)=client_hello, length(3), version(2), random(32), session id,
    // cipher suites, compression methods, extensions.
    let mut p = Cursor(hs);
    if p.u8()? != 1 {
        return None;
    }
    let len = p.u24()? as usize;
    let mut p = Cursor(p.take(len)?);
    p.take(2 + 32)?;
    let sid = p.u8()? as usize;
    p.take(sid)?;
    let cs = p.u16()? as usize;
    p.take(cs)?;
    let cm = p.u8()? as usize;
    p.take(cm)?;
    let ext_len = p.u16()? as usize;
    let mut e = Cursor(p.take(ext_len)?);
    while !e.0.is_empty() {
        let ty = e.u16()?;
        let l = e.u16()? as usize;
        let body = e.take(l)?;
        if ty == 0 {
            let mut s = Cursor(body);
            let list = s.u16()? as usize;
            let mut s = Cursor(s.take(list)?);
            while !s.0.is_empty() {
                let kind = s.u8()?;
                let n = s.u16()? as usize;
                let name = s.take(n)?;
                if kind == 0 {
                    return std::str::from_utf8(name).ok().map(|n| Some(n.to_string()));
                }
            }
        }
    }
    Some(None)
}

struct Cursor<'a>(&'a [u8]);
impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }
    fn u24(&mut self) -> Option<u32> {
        self.take(3)
            .map(|b| u32::from_be_bytes([0, b[0], b[1], b[2]]))
    }
}

/// The resolver's answers an allowlisted name may hand out: public IPv4 addresses only (v4-mapped
/// IPv6 judged as the IPv4 address it carries). Loopback, private (RFC 1918, CGNAT, ULA),
/// link-local, multicast, unspecified and reserved answers would let a vendor subdomain or a
/// dangling CNAME reach this Mac or the LAN (network.md: never), so they are dropped and returned
/// (this Mac's own addresses too, `own`: a public address on a network without NAT),
/// second for the log; other IPv6 answers are not carried (the allowlist modes are IPv4 only).
fn public_v4_answers(
    answers: Vec<std::net::IpAddr>,
    own: &[std::net::IpAddr],
) -> (Vec<Ipv4Addr>, Vec<String>) {
    let (mut ok, mut dropped) = (Vec::new(), Vec::new());
    for a in answers {
        match addr::canonical(a) {
            std::net::IpAddr::V4(v4)
                if addr::classify_v4(v4) == addr::Class::Public
                    && !own
                        .iter()
                        .any(|o| addr::canonical(*o) == std::net::IpAddr::V4(v4)) =>
            {
                if !ok.contains(&v4) {
                    ok.push(v4);
                }
            }
            std::net::IpAddr::V6(v6) if addr::classify_v6(v6) == addr::Class::Public => {}
            other => dropped.push(other.to_string()),
        }
    }
    (ok, dropped)
}

/// The kind of a connection's first bytes, for the egress log.
fn claim_kind(claim: &Claim) -> &'static str {
    match claim {
        Claim::Incomplete => "incomplete",
        Claim::Tls(_) => "tls",
        Claim::TlsNoName => "tls_no_name",
        Claim::Http(_) => "http",
        Claim::HttpNoHost => "http_no_host",
        Claim::Raw => "raw",
    }
}

/// The decision for a connection's first bytes.
pub fn verdict(list: &[&str], claim: &Claim, port: u16) -> std::result::Result<String, String> {
    match claim {
        Claim::Tls(h) | Claim::Http(h) => {
            host_allowed(list, h).ok_or_else(|| format!("host {h:?} not allowlisted"))
        }
        Claim::TlsNoName => Err("TLS without a server name".into()),
        Claim::HttpNoHost => Err("HTTP without a Host header".into()),
        Claim::Raw if raw_port_allowed(port) => Ok(String::new()),
        Claim::Raw => Err(format!("non-TLS, non-HTTP traffic to port {port}")),
        Claim::Incomplete => Err("no request".into()),
    }
}

// ---------- the proxy process ----------

struct Proxy {
    mode: Mode,
    /// A test run's extra hosts (empty otherwise), reached only by exact name and only as TLS on
    /// 443 ([`run_verdict`]): their lookups and connections are logged with `"test_allow": true`.
    test: Vec<&'static str>,
    /// The revocation servers this proxy reaches ([`revocation_list`]; empty when off).
    revocation: &'static [&'static str],
    /// Addresses handed out by `R`, with the names each was resolved for and when (oldest
    /// first, at most [`NAMES_PER_ADDRESS`], one entry per name).
    names: Mutex<HashMap<Ipv4Addr, Vec<(String, Instant)>>>,
    log: Mutex<File>,
    pair: Mutex<TcpListener>,
    next_id: AtomicU64,
    /// Battle.net with [`BLIZZARD_GAME_ENV`] on: nameless connections to [`BLIZZARD_GAME_V4`]
    /// on [`BLIZZARD_GAME_PORTS`] are relayed, each counted here and logged with its count.
    blizzard_game: bool,
    blizzard_game_conns: AtomicU64,
}

fn now_ms() -> u64 {
    crate::run::now_ms()
}

impl Proxy {
    /// Whether `host` is reached only through the test run's extra hosts.
    fn test_only(&self, host: &str) -> bool {
        test_host(&self.test, host).is_some() && host_allowed(self.mode.hosts(), host).is_none()
    }

    /// Whether `host` is reached only through [`REVOCATION_HOSTS`].
    fn revocation_only(&self, host: &str) -> bool {
        revocation_host(self.revocation, host).is_some()
            && host_allowed(self.mode.hosts(), host).is_none()
    }

    fn log(&self, v: Value) {
        if let Ok(mut f) = self.log.lock() {
            let mut line = v.to_string();
            line.push('\n');
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn resolve(&self, name: &str) -> Option<Vec<Ipv4Addr>> {
        let Some(host) = host_allowed(self.mode.hosts(), name)
            .or_else(|| test_host(&self.test, name))
            .or_else(|| revocation_host(self.revocation, name))
        else {
            self.log(json!({"ts_ms": now_ms(), "event": "dns_refused", "host": name}));
            return None;
        };
        let t = Instant::now();
        let (ips, private) = public_v4_answers(
            (host.as_str(), 443)
                .to_socket_addrs()
                .map(|it| it.map(|a| a.ip()).collect())
                .unwrap_or_default(),
            &addr::interface_addrs(),
        );
        let ms = t.elapsed().as_millis() as u64;
        if !private.is_empty() {
            self.log(json!({"ts_ms": now_ms(), "event": "dns_private", "host": host, "dropped": private}));
        }
        let mut v = json!({"ts_ms": now_ms(), "event": "dns", "host": host, "ips": ips, "ms": ms});
        if self.test_only(&host) {
            v["test_allow"] = json!(true);
        }
        if self.revocation_only(&host) {
            v["revocation"] = json!(true);
        }
        self.log(v);
        if ips.is_empty() {
            return None;
        }
        self.remember(&ips, &host);
        Some(ips)
    }

    /// Adds `host` to the names of each of `ips` (never replacing another name).
    fn remember(&self, ips: &[Ipv4Addr], host: &str) {
        if let Ok(mut m) = self.names.lock() {
            let now = Instant::now();
            for ip in ips {
                let v = m.entry(*ip).or_default();
                v.retain(|(n, _)| n != host);
                v.push((host.to_string(), now));
                if v.len() > NAMES_PER_ADDRESS {
                    v.remove(0);
                }
            }
        }
    }

    /// A loopback TCP pair: (end for the environment, end the proxy relays).
    fn pair(&self) -> io::Result<(TcpStream, TcpStream)> {
        let l = self
            .pair
            .lock()
            .map_err(|_| io::Error::other("pair lock"))?;
        let client = TcpStream::connect(l.local_addr()?)?;
        let want = client.local_addr()?;
        // Only our own connect may become the pair: anything else on the port is dropped.
        for _ in 0..8 {
            let (s, peer) = l.accept()?;
            if peer == want {
                return Ok((client, s));
            }
        }
        Err(io::Error::other("loopback pair mismatch"))
    }

    fn handle(self: &Arc<Self>, sock: UnixStream) {
        let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
        let mut line = String::new();
        let mut r = BufReader::new(sock.take(320));
        if r.read_line(&mut line).is_err() {
            return;
        }
        let mut sock = r.into_inner().into_inner();
        let line = line.trim_end();
        if let Some(name) = line.strip_prefix("R ") {
            let reply = match self.resolve(name) {
                Some(ips) => {
                    let s: Vec<String> = ips.iter().map(|i| i.to_string()).collect();
                    format!("OK {}\n", s.join(" "))
                }
                None => "NO\n".to_string(),
            };
            let _ = sock.write_all(reply.as_bytes());
        } else if let Some(rest) = line.strip_prefix("C ") {
            self.connect(&sock, rest);
        }
    }

    fn connect(self: &Arc<Self>, sock: &UnixStream, req: &str) {
        let parsed = req
            .split_once(' ')
            .and_then(|(ip, port)| Some((ip.parse::<Ipv4Addr>().ok()?, port.parse::<u16>().ok()?)));
        let Some((ip, port)) = parsed else {
            let _ = (&*sock).write_all(b"NO\n");
            return;
        };
        let named = self
            .names
            .lock()
            .ok()
            .and_then(|m| m.get(&ip).cloned())
            .unwrap_or_default();
        let name = named.last().map(|(n, _)| n.clone());
        let game = name.is_none() && self.blizzard_game && blizzard_game_allowed(ip, port);
        let refuse = match &name {
            None if game => None,
            None => Some("address not resolved through the proxy for an allowlisted host"),
            Some(_) if !self.mode.port_allowed(port) => Some("port not allowed"),
            Some(_) => None,
        };
        if let Some(why) = refuse {
            let mut v = json!({"ts_ms": now_ms(), "event": "refused", "ip": ip.to_string(), "port": port, "host": name, "reason": why});
            let names: Vec<&str> = named.iter().map(|(n, _)| n.as_str()).collect();
            if refused_revocation(self.mode, self.revocation, None, &names) {
                v["revocation"] = json!(true);
            }
            self.log(v);
            let _ = (&*sock).write_all(b"NO\n");
            return;
        }
        let (client, relay) = match self.pair() {
            Ok(p) => p,
            Err(e) => {
                self.log(json!({"ts_ms": now_ms(), "event": "error", "ip": ip.to_string(), "port": port, "reason": e.to_string()}));
                let _ = (&*sock).write_all(b"NO\n");
                return;
            }
        };
        // Ours is kept until the requester closed its request socket (it has then received the
        // descriptor): closing it while the descriptor was still in flight let XNU's in-flight
        // descriptor collection reset the guest's end, so the first bytes never came ("no
        // request") and the app's connect failed (curl exit 7, the TLS probe's first attempt on
        // every rc; the same trap occurred in the internet broker).
        if !net::send_fd(sock, b"OK\n", &client, Duration::from_secs(5)) {
            return;
        }
        drop(client);
        let me = self.clone();
        // no thread: the closure (the relay's end) is dropped and the client reads EOF
        let _ = std::thread::Builder::new()
            .name("relay".into())
            .spawn(move || me.relay(relay, ip, port, named, game));
    }

    /// `game`: a nameless connection to a Blizzard game server ([`blizzard_game_allowed`]),
    /// relayed whatever its first bytes are (the game protocol names no host).
    fn relay(
        &self,
        down: TcpStream,
        ip: Ipv4Addr,
        port: u16,
        named: Vec<(String, Instant)>,
        game: bool,
    ) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let start = now_ms();
        let t0 = Instant::now();
        let _ = down.set_read_timeout(Some(Duration::from_secs(20)));
        let mut first = Vec::with_capacity(4096);
        let mut buf = [0u8; 16 << 10];
        let claim = loop {
            let c = classify(&first);
            if c != Claim::Incomplete || first.len() >= 16 << 10 {
                break c;
            }
            match (&down).read(&mut buf[..(16 << 10) - first.len()]) {
                Ok(0) | Err(_) => break classify(&first),
                Ok(n) => first.extend_from_slice(&buf[..n]),
            }
        };
        // most recent first; a lookup vouches for nameless TLS only while it is recent
        let names: Vec<(String, bool)> = named
            .iter()
            .rev()
            .map(|(n, t)| (n.clone(), t.elapsed() <= SERVICE_NAME_MAX_AGE))
            .collect();
        let latest = names.first().map(|(n, _)| n.clone()).unwrap_or_default();
        let mut base = json!({"id": id, "ts_ms": start, "ip": ip.to_string(), "port": port, "resolved_for": latest});
        if names.len() > 1 {
            base["also_for"] = json!(names[1..].iter().map(|(n, _)| n).collect::<Vec<_>>());
        }
        if !matches!(claim, Claim::Tls(_) | Claim::Http(_)) {
            base["claim"] = json!(claim_kind(&claim));
        }
        if game {
            base["blizzard_game"] =
                json!(self.blizzard_game_conns.fetch_add(1, Ordering::Relaxed) + 1);
        }
        let verdict = if game && !matches!(claim, Claim::Http(_)) {
            Ok(Plan {
                host: latest.clone(),
                by: latest.clone(),
                revocation: false,
            })
        } else {
            relay_plan(self.mode, &self.test, self.revocation, &claim, port, &names)
        };
        let plan = match verdict {
            Ok(p) => p,
            Err(why) => {
                let mut v = base;
                v["event"] = json!("refused");
                v["claim"] = json!(claim_kind(&claim));
                v["reason"] = json!(why);
                let names: Vec<&str> = names.iter().map(|(n, _)| n.as_str()).collect();
                if refused_revocation(self.mode, self.revocation, Some(&claim), &names) {
                    v["revocation"] = json!(true);
                }
                self.log(v);
                let _ = down.shutdown(Shutdown::Both);
                return;
            }
        };
        let host = plan.host.clone();
        if plan.by != latest {
            base["resolved_for"] = json!(plan.by);
        }
        if self.test_only(&host) || self.test_only(&plan.by) {
            base["test_allow"] = json!(true);
        }
        if plan.revocation {
            base["revocation"] = json!(true);
        }
        let up = match TcpStream::connect_timeout(
            &SocketAddr::V4(SocketAddrV4::new(ip, port)),
            Duration::from_secs(10),
        ) {
            Ok(s) => s,
            Err(e) => {
                let mut v = base;
                v["event"] = json!("connect_failed");
                v["host"] = json!(host);
                v["reason"] = json!(e.to_string());
                self.log(v);
                let _ = down.shutdown(Shutdown::Both);
                return;
            }
        };
        let _ = down.set_read_timeout(None);
        let _ = up.set_nodelay(true);
        let _ = down.set_nodelay(true);
        let http = matches!(claim, Claim::Http(_));
        let mut sent = 0u64;
        if !http && (&up).write_all(&first).is_ok() {
            sent = first.len() as u64;
        }
        let (d2, u2) = match (down.try_clone(), up.try_clone()) {
            (Ok(d), Ok(u)) => (d, u),
            _ => return,
        };
        let Ok(back) = std::thread::Builder::new()
            .name("relay-back".into())
            .spawn(move || pump(u2, d2))
        else {
            let _ = up.shutdown(Shutdown::Both);
            let _ = down.shutdown(Shutdown::Both);
            return;
        };
        // Plaintext HTTP is checked request by request (keep-alive, absolute-form targets): the
        // first request alone does not decide where the rest go on a shared CDN edge.
        let mut closed = None;
        if http {
            // the mode's hosts only, or on a revocation connection its own revocation server only,
            // by exact name: a test host is never reached over plaintext HTTP, and a connection
            // that started at a CA's edge never carries a request for a vendor's host (nor the
            // reverse)
            let (list, exact) = plan.guard(self.mode);
            let (n, why, _) = guard_http(&list, exact, None, port, &down, &mut &up, first);
            sent += n;
            closed = why;
            let _ = up.shutdown(Shutdown::Write);
            let _ = down.shutdown(Shutdown::Read);
            if closed.is_some() {
                let _ = up.shutdown(Shutdown::Both);
                let _ = down.shutdown(Shutdown::Both);
            }
        } else {
            sent += pump(down, up);
        }
        let recv = back.join().unwrap_or(0);
        let mut v = base;
        v["event"] = json!("connection");
        v["host"] = json!(host);
        if let Some(why) = closed {
            v["refused_request"] = json!(why);
        }
        v["sent"] = json!(sent);
        v["recv"] = json!(recv);
        v["ms"] = json!(t0.elapsed().as_millis() as u64);
        self.log(v);
    }
}

/// Copy until EOF or error; then half-close the writer. Returns the bytes copied.
fn pump(mut from: TcpStream, mut to: TcpStream) -> u64 {
    let n = copy_counted(&mut from, &mut to);
    let _ = to.shutdown(Shutdown::Write);
    let _ = from.shutdown(Shutdown::Read);
    n
}

/// Copies until end of stream or the first error and returns the bytes forwarded, so a connection
/// that ends in a reset still logs what crossed it (io::copy's error dropped the count: a guest
/// that finished a TLS handshake and closed with unread data logged its ClientHello alone).
fn copy_counted<R: Read, W: Write>(from: &mut R, to: &mut W) -> u64 {
    let mut buf = vec![0u8; 16 << 10];
    let mut n = 0u64;
    loop {
        match from.read(&mut buf) {
            Ok(0) => return n,
            Ok(k) => {
                if to.write_all(&buf[..k]).is_err() {
                    return n;
                }
                n += k as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return n,
        }
    }
}

/// Largest HTTP/1 header block, request line or chunk-size line the guard reads.
const HTTP_HEAD_MAX: usize = 16 << 10;

/// Largest request body (Content-Length) and chunk the guard forwards: a launcher's plaintext
/// requests are small, and a size an edge could truncate (2^32 + n) must never pass.
const HTTP_BODY_MAX: u64 = 64 << 20;

/// A control character other than HTAB (CR and LF included: the head is split on CRLF first,
/// so any CR or LF left in a line is a bare one an LF-tolerant edge would take as a line end).
fn has_ctl(s: &str) -> bool {
    s.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f)
}

/// An RFC 9110 field name (token of tchar).
fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// The body framing of one HTTP/1 request (RFC 9112 6.3).
#[derive(Debug, PartialEq, Eq)]
enum HttpBody {
    None,
    Length(u64),
    Chunked,
}

/// Check one HTTP/1 request head (request line and header fields, without the blank line):
/// the method, the Host field (exactly one, allowlisted) and an absolute-form target (its host
/// must be the Host field's: RFC 9112 3.2.2 makes the target win, so a foreign one would pick
/// another customer of a shared CDN edge). CONNECT, Upgrade (the stream would stop being
/// requests), obsolete line folding and ambiguous framing (both Content-Length and
/// Transfer-Encoding, two different lengths, a coding other than chunked) are refused.
fn http_request_check(
    list: &[&str],
    exact: bool,
    head: &[u8],
    port: u16,
) -> std::result::Result<HttpBody, String> {
    let head = std::str::from_utf8(head).map_err(|_| "request head is not UTF-8".to_string())?;
    if head.split("\r\n").any(has_ctl) {
        return Err("control character (bare CR or LF) in the request head".into());
    }
    let mut lines = head.split("\r\n");
    let line = lines.next().unwrap_or("");
    // an edge may split the request line on any whitespace (RFC 9112 3), so an HTAB would make
    // it read another target than the one checked here; Unicode whitespace too, and a request
    // line is ASCII
    if line.contains('\t') {
        return Err(format!("HTAB in the request line {:?}", truncate(line)));
    }
    if !line.is_ascii() {
        return Err(format!("non-ASCII request line {:?}", truncate(line)));
    }
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(format!("bad request line {:?}", truncate(line)));
    };
    if !HTTP_METHODS
        .iter()
        .any(|m| &m[..m.len() - 1] == method.as_bytes())
    {
        return Err(format!("method {:?} not allowed", truncate(method)));
    }
    if method == "CONNECT" {
        return Err("CONNECT not allowed".into());
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(format!("version {:?} not allowed", truncate(version)));
    }
    let (mut host, mut length, mut chunked, mut coded) =
        (None::<String>, None::<u64>, false, false);
    for l in lines {
        if l.starts_with([' ', '\t']) {
            return Err("obsolete header line folding".into());
        }
        let Some((k, v)) = l.split_once(':') else {
            return Err(format!("bad header line {:?}", truncate(l)));
        };
        if !is_token(k) {
            return Err(format!("bad header name {:?}", truncate(k)));
        }
        // a server that maps `_` to `-` (CGI-style) would see framing or a Host we never checked
        let dashed = k.replace('_', "-");
        if dashed != k
            && ["transfer-encoding", "content-length", "host"]
                .iter()
                .any(|n| dashed.eq_ignore_ascii_case(n))
        {
            return Err(format!("header name {:?} with underscores", truncate(k)));
        }
        let v = v.trim_matches([' ', '\t']);
        if k.eq_ignore_ascii_case("host") {
            if host.is_some() {
                return Err("more than one Host header".into());
            }
            host = Some(v.to_string());
        } else if k.eq_ignore_ascii_case("content-length") {
            let n: u64 = v
                .parse()
                .ok()
                .filter(|_| v.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| format!("bad Content-Length {:?}", truncate(v)))?;
            if length.is_some_and(|m| m != n) {
                return Err("two different Content-Length headers".into());
            }
            if n > HTTP_BODY_MAX {
                return Err(format!("Content-Length {n} over the guard's limit"));
            }
            length = Some(n);
        } else if k.eq_ignore_ascii_case("transfer-encoding") {
            for c in v.split(',').map(|c| c.trim_matches([' ', '\t'])) {
                if c.eq_ignore_ascii_case("chunked") && !chunked {
                    chunked = true;
                } else {
                    coded = true;
                }
            }
        } else if k.eq_ignore_ascii_case("upgrade") {
            return Err("Upgrade not allowed on a checked HTTP connection".into());
        } else if k.eq_ignore_ascii_case("expect") {
            // an edge that answers before the body treats the body as the next request
            return Err("Expect not allowed on a checked HTTP connection".into());
        }
    }
    let Some(host) = host else {
        return Err("HTTP without a Host header".into());
    };
    let host_only = |a: &str| -> String {
        match a.rsplit_once(':') {
            Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => h.to_string(),
            _ => a.to_string(),
        }
    };
    let allowed = host_allowed(list, &host_only(&host))
        .filter(|h| !exact || list.contains(&h.as_str()))
        .ok_or_else(|| format!("host {:?} not allowlisted", truncate(&host)))?;
    if !target.starts_with('/') && target != "*" {
        let lower = target.to_ascii_lowercase();
        let rest = lower
            .strip_prefix("http://")
            .or_else(|| lower.strip_prefix("https://"))
            .ok_or_else(|| format!("target {:?} not allowed", truncate(target)))?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            return Err("userinfo in the request target".into());
        }
        let t = host_allowed(list, &host_only(authority))
            .filter(|h| !exact || list.contains(&h.as_str()))
            .ok_or_else(|| format!("target host {:?} not allowlisted", truncate(authority)))?;
        if t != allowed {
            return Err(format!(
                "target host {t:?} is not the Host header's {allowed:?}"
            ));
        }
        // an edge that honours the target's port would reach another port of the origin
        if let Some((_, p)) = authority.rsplit_once(':')
            && p.parse::<u16>() != Ok(port)
        {
            return Err(format!(
                "target port {:?} is not the connection's {port}",
                truncate(p)
            ));
        }
    }
    if coded || (chunked && length.is_some()) || (chunked && version == "HTTP/1.0") {
        return Err("ambiguous or unsupported message framing".into());
    }
    if matches!(method, "GET" | "HEAD" | "OPTIONS" | "DELETE")
        && (chunked || length.unwrap_or(0) > 0)
    {
        // an edge that ignores such a body would read it as the next request
        return Err(format!("{method} with a body"));
    }
    Ok(match (chunked, length) {
        (true, _) => HttpBody::Chunked,
        (false, Some(n)) if n > 0 => HttpBody::Length(n),
        _ => HttpBody::None,
    })
}

fn truncate(s: &str) -> String {
    s.chars().take(80).collect()
}

/// The client's side of a plaintext HTTP connection, request by request: each request head is
/// checked by http_request_check before it and its body (counted, never parsed for headers) go
/// upstream; the first refused request closes the connection, so nothing after it reaches the
/// server. Returns the bytes forwarded, why it closed early (if it did), and whether a request
/// passed only through a test run's extra hosts (refused by `base`, the mode's own list; None:
/// no test hosts). `exact`: `list`'s names only, never a subdomain of one.
fn guard_http<R: Read, W: Write>(
    list: &[&str],
    exact: bool,
    base: Option<&[&str]>,
    port: u16,
    mut from: R,
    to: &mut W,
    first: Vec<u8>,
) -> (u64, Option<String>, bool) {
    let mut test_hit = false;
    let mut buf = first;
    let mut sent = 0u64;
    let mut chunk = vec![0u8; 16 << 10];
    let mut fill = move |buf: &mut Vec<u8>| -> bool {
        match from.read(&mut chunk) {
            Ok(0) | Err(_) => false,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                true
            }
        }
    };
    let send = |to: &mut W, b: &[u8], sent: &mut u64| -> bool {
        if to.write_all(b).is_err() {
            return false;
        }
        *sent += b.len() as u64;
        true
    };
    let mut n = 0u32;
    loop {
        let end = loop {
            if let Some(e) = find(&buf, b"\r\n\r\n").filter(|e| *e <= HTTP_HEAD_MAX) {
                break e;
            }
            if buf.len() > HTTP_HEAD_MAX {
                return (
                    sent,
                    Some(format!("request {n}: header block over 16 KiB")),
                    test_hit,
                );
            }
            if !fill(&mut buf) {
                let tail =
                    (!buf.is_empty()).then(|| format!("request {n}: incomplete request head"));
                return (sent, tail, test_hit);
            }
        };
        let body = match http_request_check(list, exact, &buf[..end], port) {
            Ok(b) => b,
            Err(why) => return (sent, Some(format!("request {n}: {why}")), test_hit),
        };
        test_hit |= base.is_some_and(|b| http_request_check(b, false, &buf[..end], port).is_err());
        let head: Vec<u8> = buf.drain(..end + 4).collect();
        if !send(to, &head, &mut sent) {
            return (sent, None, test_hit);
        }
        let copy = |len: u64,
                    buf: &mut Vec<u8>,
                    to: &mut W,
                    sent: &mut u64,
                    fill: &mut dyn FnMut(&mut Vec<u8>) -> bool|
         -> bool {
            let mut left = len;
            while left > 0 {
                if buf.is_empty() && !fill(buf) {
                    return false;
                }
                let k = left.min(buf.len() as u64) as usize;
                let part: Vec<u8> = buf.drain(..k).collect();
                if !send(to, &part, sent) {
                    return false;
                }
                left -= k as u64;
            }
            true
        };
        let line_end =
            |buf: &mut Vec<u8>, fill: &mut dyn FnMut(&mut Vec<u8>) -> bool, max: usize| loop {
                if let Some(i) = find(buf, b"\r\n") {
                    break Some(i);
                }
                if buf.len() > max || !fill(buf) {
                    break None;
                }
            };
        match body {
            HttpBody::None => {}
            HttpBody::Length(len) => {
                if !copy(len, &mut buf, to, &mut sent, &mut fill) {
                    return (sent, None, test_hit);
                }
            }
            HttpBody::Chunked => loop {
                let Some(i) = line_end(&mut buf, &mut fill, 4096) else {
                    return (
                        sent,
                        Some(format!("request {n}: bad chunk-size line")),
                        test_hit,
                    );
                };
                // hex digits only: no extensions, no whitespace, no bare CR/LF (an edge could
                // end the line elsewhere), at most HTTP_BODY_MAX
                let size_text = &buf[..i];
                let Some(size) = (!size_text.is_empty()
                    && size_text.len() <= 8
                    && size_text.iter().all(u8::is_ascii_hexdigit))
                .then(|| u64::from_str_radix(std::str::from_utf8(size_text).ok()?, 16).ok())
                .flatten()
                .filter(|s| *s <= HTTP_BODY_MAX) else {
                    return (sent, Some(format!("request {n}: bad chunk size")), test_hit);
                };
                let line: Vec<u8> = buf.drain(..i + 2).collect();
                if !send(to, &line, &mut sent) {
                    return (sent, None, test_hit);
                }
                if size == 0 {
                    // no trailer fields: the next two bytes end the message
                    while buf.len() < 2 {
                        if !fill(&mut buf) {
                            return (sent, None, test_hit);
                        }
                    }
                    if &buf[..2] != b"\r\n" {
                        return (
                            sent,
                            Some(format!("request {n}: chunked trailer fields")),
                            test_hit,
                        );
                    }
                    buf.drain(..2);
                    if !send(to, b"\r\n", &mut sent) {
                        return (sent, None, test_hit);
                    }
                    break;
                }
                if !copy(size, &mut buf, to, &mut sent, &mut fill) {
                    return (sent, None, test_hit);
                }
                while buf.len() < 2 {
                    if !fill(&mut buf) {
                        return (sent, None, test_hit);
                    }
                }
                if &buf[..2] != b"\r\n" {
                    return (
                        sent,
                        Some(format!("request {n}: chunk without CRLF")),
                        test_hit,
                    );
                }
                buf.drain(..2);
                if !send(to, b"\r\n", &mut sent) {
                    return (sent, None, test_hit);
                }
            },
        }
        n += 1;
    }
}

/// Proxy options from its command line.
#[derive(Debug)]
struct Opts {
    socket: PathBuf,
    log: PathBuf,
    env_dir: PathBuf,
    mode: Mode,
    /// The internet mode's policy file.
    policy: Option<PathBuf>,
    /// A test run's title (`--test-title`): its [`test_hosts`] join the allowlist.
    test_title: Option<String>,
    /// `--blizzard-game 1` (Battle.net only): [`BLIZZARD_GAME_V4`] is reachable.
    blizzard_game: bool,
    /// False with `--revocation-hosts 0` ([`REVOCATION_ENV`]).
    revocation: bool,
}

fn parse_opts(args: &[String]) -> Option<Opts> {
    let mut socket = None;
    let mut log = None;
    let mut env_dir = None;
    let mut mode = None;
    let mut policy = None;
    let mut test_title = None;
    let mut blizzard_game = false;
    let mut revocation = true;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let v = it.next()?;
        match a.as_str() {
            "--socket" => socket = Some(PathBuf::from(v)),
            "--log" => log = Some(PathBuf::from(v)),
            "--env-dir" => env_dir = Some(PathBuf::from(v)),
            "--mode" => mode = Mode::parse(v),
            "--policy" => policy = Some(PathBuf::from(v)),
            "--test-title" => test_title = Some(v.clone()),
            "--blizzard-game" if switch_on(Some(v)) => blizzard_game = true,
            "--revocation-hosts" if v == "0" => revocation = false,
            _ => return None,
        }
    }
    Some(Opts {
        socket: socket?,
        log: log?,
        env_dir: env_dir?,
        mode: mode?,
        policy,
        test_title,
        blizzard_game,
        revocation,
    })
    .filter(|o| (o.mode == Mode::Internet) == o.policy.is_some())
    .filter(|o| !o.blizzard_game || o.mode == Mode::Battlenet)
    // the controller checked the switch at env_create; the proxy still takes only a listed title
    .filter(|o| {
        o.test_title
            .as_deref()
            .is_none_or(|t| test_hosts(o.mode, t, true).is_some())
    })
}

/// `vmmate __egress-proxy --socket <s> --log <l> --env-dir <d> --mode steam`.
/// Runs until its socket or environment disappears (or the controller stops it).
pub fn proxy_main(args: &[String]) -> i32 {
    let Some(o) = parse_opts(args) else {
        eprintln!(
            "usage: vmmate {PROXY_ARG} --socket <path> --log <path> --env-dir <dir> --mode steam|epic|rockstar|ea|battlenet|gog|ubisoft|internet [--policy <path>]"
        );
        return 2;
    };
    match serve(&o) {
        Ok(()) => 0,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => EXIT_ANOTHER,
        Err(e) => {
            eprintln!("vmmate egress proxy: {e}");
            1
        }
    }
}

/// Bind the broker's socket 0600 from creation (umask 077 around the bind): no chmod by path
/// afterwards, which a link swapped into the guest-writable server dir would redirect. The
/// umask is the process's: when the watchdog binds again, other threads creating files
/// meanwhile get 077 too, which is only stricter (the broker's own files are 0600 anyway),
/// and only this function changes it.
fn bind_private(socket: &Path) -> io::Result<UnixListener> {
    let _ = std::fs::remove_file(socket);
    // SAFETY: umask only changes this process's file-creation mask.
    let old = unsafe { libc::umask(0o077) };
    let listener = UnixListener::bind(socket);
    // SAFETY: as above, restoring it.
    unsafe { libc::umask(old) };
    listener
}

/// Exit status of an internet broker that found another one running for its environment
/// (holding [`LOCK_NAME`]): [`ensure_proxy`] waits for that one's socket instead.
pub const EXIT_ANOTHER: i32 = 3;
/// In the broker's directory (`<home>/egress/<env>`, which no guest can write): the lock a
/// running broker holds, and the state it leaves (`running`, or `stopped` after a stop that
/// cut every connection).
pub const LOCK_NAME: &str = "broker.lock";
pub const STATE_NAME: &str = "broker.state";

/// What the controller can tell about an environment's internet broker from its directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerState {
    /// No broker ran (no lock file).
    Never,
    /// One runs (holds the lock).
    Running,
    /// The last one stopped and cut its connections (or the controller dealt with its end).
    Stopped,
    /// The last one ended without its stop (a crash, a kill): connections it handed over may
    /// still be open in the environment, out of reach of every switch.
    Died,
}

fn flock_nb(f: &File, how: i32) -> io::Result<()> {
    // SAFETY: flock on a descriptor we own.
    if unsafe { libc::flock(f.as_raw_fd(), how | libc::LOCK_NB) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_lock(dir: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(LOCK_NAME))
}

/// Take the broker lock of `dir`, waiting up to 2 s (the controller tests it for a moment):
/// None when another broker holds it.
pub(crate) fn take_broker_lock(dir: &Path) -> io::Result<Option<crate::lockfile::LockFile>> {
    let f = open_lock(dir)?;
    for _ in 0..40 {
        match flock_nb(&f, libc::LOCK_EX) {
            Ok(()) => return Ok(Some(crate::lockfile::LockFile::held(f))),
            Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

pub(crate) fn write_broker_state(dir: &Path, state: &str) {
    let tmp = dir.join(format!("{STATE_NAME}.tmp"));
    if std::fs::write(&tmp, state).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join(STATE_NAME));
    }
}

/// The internet broker's state from its directory (the controller's view).
///
/// The check takes the lock shared, for a moment: a broker holds it exclusive, so it shows
/// as running, while two controllers checking at once share it and both see the truth (an
/// exclusive check made one of them take the other's check for a running broker and miss a
/// broker that died: re-review 2026-10-28). A broker starting meanwhile waits for it.
pub fn broker_state(dir: &Path) -> BrokerState {
    if !dir.join(LOCK_NAME).exists() {
        return BrokerState::Never;
    }
    let Ok(f) = open_lock(dir) else {
        return BrokerState::Never;
    };
    if flock_nb(&f, libc::LOCK_SH).is_err() {
        return BrokerState::Running;
    }
    crate::lockfile::release(f);
    match std::fs::read_to_string(dir.join(STATE_NAME)) {
        Ok(s) if s.trim() == "running" => BrokerState::Died,
        _ => BrokerState::Stopped,
    }
}

/// Per broker stop (tests): its directory, its state file and the live connection counts
/// right after the cut, before "stopped" is written.
#[cfg(test)]
type AtCut = Vec<(PathBuf, String, (usize, usize))>;
#[cfg(test)]
static AT_CUT: Mutex<AtCut> = Mutex::new(Vec::new());

#[cfg(test)]
fn lk_at_cut() -> std::sync::MutexGuard<'static, AtCut> {
    AT_CUT.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
fn read_state(dir: &Path) -> String {
    std::fs::read_to_string(dir.join(STATE_NAME)).unwrap_or_default()
}

/// The controller dealt with a broker that died (it stopped the environment's processes).
pub fn broker_died_handled(dir: &Path) {
    write_broker_state(dir, "stopped");
}

/// In the broker's directory: the socket path the running broker serves, and the controller's
/// request that it stop. fix-r14: an env_reset re-clones the prefix, so its wineserver
/// directory (`server-<dev>-<ino>`) and with it the broker's socket path change, while the old
/// broker kept the environment's lock for up to 30 s, serving the old path: the first start
/// after the reset failed ("runs but does not answer"). A reset and a destroy now ask the
/// broker to stop, and [`ensure_proxy`] stops a broker serving another path (or none) itself.
pub const SOCKET_RECORD_NAME: &str = "broker.socket";
pub const STOP_NAME: &str = "broker.stop";

/// A broker that took its lock records its nonce (fresh per broker) and the socket it serves:
/// `<nonce>\n<socket path>`. A stop request names the nonce of the broker it was meant for, so
/// one written for an earlier broker (a controller that read the record just before this broker
/// replaced it) never stops this one (review 2026-10-28). Returns the nonce.
pub(crate) fn broker_started(dir: &Path, socket: &Path) -> io::Result<String> {
    use std::os::unix::ffi::OsStrExt;
    let nonce = crate::hostid::new_seed().map_err(|e| io::Error::other(e.to_string()))?;
    let _ = std::fs::remove_file(dir.join(STOP_NAME));
    let mut rec = format!("{nonce}\n").into_bytes();
    rec.extend_from_slice(socket.as_os_str().as_bytes());
    let tmp = dir.join(format!("{SOCKET_RECORD_NAME}.tmp"));
    std::fs::write(&tmp, rec)?;
    std::fs::rename(&tmp, dir.join(SOCKET_RECORD_NAME))?;
    Ok(nonce)
}

/// The running broker's record in `dir`: its nonce and socket path. None: no record (a broker
/// before fix-r14); no nonce: the first fix-r14 brokers' record (the socket path alone), which
/// stop on any request.
pub(crate) fn broker_record(dir: &Path) -> Option<(Option<String>, PathBuf)> {
    use std::os::unix::ffi::OsStringExt;
    let b = std::fs::read(dir.join(SOCKET_RECORD_NAME)).ok()?;
    let Some(nl) = b.iter().position(|&c| c == b'\n') else {
        return Some((None, PathBuf::from(std::ffi::OsString::from_vec(b))));
    };
    let nonce = String::from_utf8(b[..nl].to_vec()).ok()?;
    let sock = PathBuf::from(std::ffi::OsString::from_vec(b[nl + 1..].to_vec()));
    Some((Some(nonce), sock))
}

/// The socket path the running broker of `dir` recorded.
fn broker_socket(dir: &Path) -> Option<PathBuf> {
    broker_record(dir).map(|(_, s)| s)
}

/// True once the controller asked this broker (`nonce`) to stop, or removed its directory.
pub(crate) fn stop_requested(dir: &Path, nonce: &str) -> bool {
    !dir.is_dir()
        || std::fs::read(dir.join(STOP_NAME)).is_ok_and(|b| b.trim_ascii() == nonce.as_bytes())
}

/// Ask the running broker of `dir` to stop (its watchdog sees the request within a second, cuts
/// every connection and ends as `Stopped`) and wait up to `wait` for its lock to be free. True
/// when no broker runs any more.
pub fn stop_broker(dir: &Path, wait: Duration) -> bool {
    if broker_state(dir) != BrokerState::Running {
        return true;
    }
    // The request names the broker it is for (one that replaces it meanwhile ignores it). A
    // broker without a nonce in its record (the first fix-r14 brokers) stops on any request;
    // one without a record (before fix-r14) cannot be asked and ends by itself once its
    // wineserver is gone: the wait below covers it when it is short enough.
    let request = match broker_record(dir) {
        Some((Some(nonce), _)) => nonce.into_bytes(),
        _ => b"stop".to_vec(),
    };
    if std::fs::write(dir.join(STOP_NAME), request).is_err() {
        return false;
    }
    let t = Instant::now();
    loop {
        if broker_state(dir) != BrokerState::Running {
            return true;
        }
        if t.elapsed() >= wait {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether the policy file in `dir` is in force, waiting up to `wait` for the running broker to
/// load it and cut what it takes away (finding 177). True without a running broker: the next one
/// reads the file before it serves, and one that died is for `Runtime::broker_died_stop`. The nudge goes over the socket, which the guest may have
/// replaced; the answer is read from the broker's directory, which no guest can write, and a
/// broker that got no nudge looks by itself within a second.
pub fn policy_in_force(dir: &Path, wait: Duration) -> bool {
    let t = Instant::now();
    let policy = dir.join("policy.json");
    let mut nudged = false;
    loop {
        if broker_state(dir) != BrokerState::Running {
            return true;
        }
        // read each time: a later change replaces the one we wait for
        let loaded = std::fs::read(dir.join(net::LOADED_NAME))
            .ok()
            .and_then(|b| serde_json::from_slice::<net::Policy>(&b).ok());
        if loaded.is_some_and(|l| l == net::Policy::load(&policy)) {
            return true;
        }
        if t.elapsed() >= wait {
            return false;
        }
        if !nudged {
            nudged = true;
            if let Some(mut s) = broker_socket(dir).and_then(|p| UnixStream::connect(p).ok()) {
                let _ = s.set_write_timeout(Some(Duration::from_millis(100)));
                let _ = s.write_all(b"L\n");
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Run the internet broker of `dir` in this process (tests); true once it answers.
#[cfg(test)]
pub(crate) fn serve_for_test(dir: &Path, server: &Path, env: &Path) -> bool {
    let o = Opts {
        socket: server.join(SOCKET_NAME),
        log: dir.join("egress.jsonl"),
        env_dir: env.to_path_buf(),
        mode: Mode::Internet,
        policy: Some(dir.join("policy.json")),
        test_title: None,
        blizzard_game: false,
        revocation: true,
    };
    let sock = o.socket.clone();
    std::thread::spawn(move || serve_internet(&o));
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(5) {
        if proxy_alive(&sock) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// An accept error the broker waits out instead of ending on: out of descriptors or buffers
/// (a guest opening connections faster than they end), or a connection gone before accept.
fn accept_error_is_transient(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(
            libc::EMFILE
                | libc::ENFILE
                | libc::ENOBUFS
                | libc::ENOMEM
                | libc::ECONNABORTED
                | libc::EINTR
                | libc::EAGAIN
        )
    ) || matches!(
        e.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

/// The listener the broker serves on, and the inode its path had when bound.
struct Bound {
    listener: Arc<UnixListener>,
    ino: Option<u64>,
}

fn bind_listener(socket: &Path) -> io::Result<Bound> {
    let l = bind_private(socket)?;
    l.set_nonblocking(true)?;
    let ino = std::fs::symlink_metadata(socket)
        .map(|m| std::os::unix::fs::MetadataExt::ino(&m))
        .ok();
    Ok(Bound {
        listener: Arc::new(l),
        ino,
    })
}

/// Keep the broker's socket bound (security review 1): when its path is gone or another
/// file stands there (the server directory is the guest's to write), bind it again. Called
/// every second by the watchdog; `log` hears of each rebind and of failures (sparsely).
fn keep_bound(
    bound: &Mutex<Bound>,
    sock: &Path,
    env: &Path,
    errors: &mut u64,
    log: &dyn Fn(Value),
) {
    let now = std::fs::symlink_metadata(sock)
        .map(|m| std::os::unix::fs::MetadataExt::ino(&m))
        .ok();
    let ours = bound.lock().map(|b| b.ino).unwrap_or(None);
    if (now.is_some() && now == ours) || !env.exists() {
        return;
    }
    match bind_listener(sock) {
        Ok(nb) => {
            if let Ok(mut b) = bound.lock() {
                *b = nb;
            }
            log(json!({"event": "rebind", "reason": "socket gone or replaced"}));
        }
        Err(e) => {
            *errors += 1;
            if errors.is_power_of_two() {
                log(json!({"event": "error", "reason": format!("rebind: {e}"), "count": *errors}));
            }
        }
    }
}

/// Remove the socket at `sock` if it is still the one bound (a stop).
fn remove_if_ours(bound: &Mutex<Bound>, sock: &Path) {
    if let Ok(b) = bound.lock()
        && std::fs::symlink_metadata(sock)
            .map(|m| std::os::unix::fs::MetadataExt::ino(&m))
            .ok()
            == b.ino
    {
        let _ = std::fs::remove_file(sock);
    }
}

/// Serve the current listener (it changes at a rebind) until `stopping`: each connection on
/// a thread of its own (no thread: the request is dropped with its socket), accept errors
/// such as running out of descriptors waited out, never the end of serving.
fn accept_loop(
    bound: &Mutex<Bound>,
    stopping: &dyn Fn() -> bool,
    serve_one: &dyn Fn(UnixStream) -> io::Result<()>,
    log: &dyn Fn(Value),
) -> io::Result<()> {
    let mut errors = 0u64;
    loop {
        if stopping() {
            return Ok(());
        }
        let Ok(l) = bound.lock().map(|b| b.listener.clone()) else {
            return Err(io::Error::other("listener lock poisoned"));
        };
        let mut p = libc::pollfd {
            fd: l.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd on the stack; the listener lives in `l` meanwhile.
        if unsafe { libc::poll(&mut p, 1, 500) } <= 0 {
            continue;
        }
        let failed = match l.accept() {
            Ok((s, _)) => {
                let _ = s.set_nonblocking(false);
                serve_one(s)
                    .err()
                    .map(|e| format!("no thread for a request: {e}"))
            }
            Err(e) if accept_error_is_transient(&e) => Some(String::new()),
            Err(e) => Some(format!("accept: {e}")),
        };
        if let Some(why) = failed {
            errors += 1;
            if !why.is_empty() && errors.is_power_of_two() {
                log(json!({"event": "error", "reason": why, "count": errors}));
            }
            // out of descriptors or threads: let requests finish (a pending connection waits
            // in the queue)
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The internet broker (net.rs): requests on the socket, the UDP loop, and a watchdog that
/// re-reads the policy every second and ends the broker when the environment or its
/// wineserver goes.
///
/// Security review 1 (2026-10-28): the socket sits in the server directory, which the guest
/// may write, so the guest can unlink or replace it. That no longer stops the broker (it used
/// to exit, leaving every handed-over connection beyond the switches): the broker binds its
/// socket again within a second and keeps serving. One broker per environment (a lock in its
/// directory, which no guest can write); every stop cuts every connection, and a broker that
/// ends without its stop is found by the controller ([`broker_state`]: `Died`), which then
/// stops the environment's processes.
fn serve_internet(o: &Opts) -> io::Result<()> {
    net::raise_nofile();
    let dir = o
        .log
        .parent()
        .ok_or_else(|| io::Error::other("no log directory"))?
        .to_path_buf();
    let Some(_lock) = take_broker_lock(&dir)? else {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another broker runs for this environment",
        ));
    };
    let log = net::Log::open(&o.log)?;
    let policy = o
        .policy
        .clone()
        .ok_or_else(|| io::Error::other("no policy file"))?;
    let net = net::Net::new(&policy, log)?;
    write_broker_state(&dir, "running");
    let nonce = match broker_started(&dir, &o.socket) {
        Ok(n) => n,
        Err(e) => {
            write_broker_state(&dir, "stopped");
            return Err(e);
        }
    };
    // bound only after the record: a controller that sees the socket answer always finds this
    // broker's nonce and socket (it could read none, or the previous broker's, in between)
    let bound = match bind_listener(&o.socket) {
        Ok(b) => Arc::new(Mutex::new(b)),
        Err(e) => {
            write_broker_state(&dir, "stopped");
            return Err(e);
        }
    };
    net.log.write(json!({"event": "start", "mode": "internet", "pid": std::process::id(), "policy": net.policy()}));
    let (sock, env) = (o.socket.clone(), o.env_dir.clone());
    let server_socket = sock.with_file_name("socket");
    let (n2, b2, d2) = (net.clone(), bound.clone(), dir.clone());
    let exit = |code| {
        if cfg!(test) {
            return;
        }
        std::process::exit(code)
    };
    let watchdog = std::thread::Builder::new()
        .name("watchdog".into())
        .spawn(move || {
            let (mut seen, mut absent, mut tick) = (false, 0u32, 0u32);
            let mut rebind_errors = 0u64;
            let log = |v: Value| n2.log.write(v);
            loop {
                std::thread::sleep(Duration::from_secs(1));
                n2.tick();
                tick += 1;
                let gone = if stop_requested(&d2, &nonce) {
                    Some("the controller asked it to stop")
                } else {
                    keep_bound(&b2, &sock, &env, &mut rebind_errors, &log);
                    if tick % 15 != 0 {
                        continue;
                    }
                    if !env.exists() {
                        Some("environment gone")
                    } else {
                        if server_socket.exists() {
                            (seen, absent) = (true, 0);
                        } else {
                            absent += 1;
                        }
                        (absent >= if seen { 2 } else { 4 })
                            .then_some("the environment's wineserver is gone")
                    }
                };
                if let Some(reason) = gone {
                    // every connection is cut before "stopped" is written (a broker that ends
                    // in between reads as died, and the controller stops the environment);
                    // the lock stays held until this thread returns (serve_internet joins it)
                    n2.log.write(json!({"event": "stop", "reason": reason}));
                    n2.shutdown();
                    #[cfg(test)]
                    lk_at_cut().push((d2.clone(), read_state(&d2), n2.counts()));
                    write_broker_state(&d2, "stopped");
                    remove_if_ours(&b2, &sock);
                    exit(0);
                    return;
                }
            }
        });
    let watchdog = match watchdog {
        Ok(w) => w,
        Err(e) => {
            net.shutdown();
            write_broker_state(&dir, "stopped");
            return Err(e);
        }
    };
    let r = accept_loop(
        &bound,
        &|| net.is_stopping(),
        &|s| {
            let n = net.clone();
            std::thread::Builder::new()
                .name("request".into())
                .spawn(move || n.handle(s))
                .map(|_| ())
        },
        &|v| net.log.write(v),
    );
    if r.is_err() {
        net.shutdown();
        write_broker_state(&dir, "stopped");
    } else {
        // the watchdog stopped the loop: the lock (`_lock`) is held until it has written
        // "stopped", or a free lock with "running" would read as a broker that died
        join_watchdog(watchdog);
    }
    r
}

/// Wait for a stopping broker's watchdog, about 5 s at most: one that hangs (a state write on a
/// stuck disk) ends the process, which frees the lock with whatever the state says.
fn join_watchdog(w: std::thread::JoinHandle<()>) {
    let t = Instant::now();
    while !w.is_finished() {
        if t.elapsed() >= WATCHDOG_JOIN {
            if cfg!(test) {
                return;
            }
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = w.join();
}

/// How long a stopping broker waits for its watchdog.
const WATCHDOG_JOIN: Duration = Duration::from_secs(5);

fn serve(o: &Opts) -> io::Result<()> {
    if o.mode == Mode::Internet {
        return serve_internet(o);
    }
    // one proxy per environment, as the internet broker (it binds its socket again too)
    let dir = o
        .log
        .parent()
        .ok_or_else(|| io::Error::other("no log directory"))?
        .to_path_buf();
    let Some(_lock) = take_broker_lock(&dir)? else {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another proxy runs for this environment",
        ));
    };
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&o.log)?;
    let pair = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let test = o
        .test_title
        .as_deref()
        .and_then(|t| test_hosts(o.mode, t, true))
        .unwrap_or_default();
    let proxy = Arc::new(Proxy {
        mode: o.mode,
        test,
        revocation: revocation_list(o.mode, o.revocation),
        names: Mutex::new(HashMap::new()),
        log: Mutex::new(log),
        pair: Mutex::new(pair),
        next_id: AtomicU64::new(1),
        blizzard_game: o.blizzard_game,
        blizzard_game_conns: AtomicU64::new(0),
    });
    let mut start = json!({"ts_ms": now_ms(), "event": "start", "mode": o.mode.name(), "pid": std::process::id(), "allow": o.mode.hosts()});
    if o.blizzard_game {
        start["blizzard_game_ports"] = json!(BLIZZARD_GAME_PORTS);
        start["blizzard_game_prefixes"] = json!(BLIZZARD_GAME_V4.len());
    }
    if o.mode != Mode::Internet {
        start["revocation"] = json!(!proxy.revocation.is_empty());
    }
    if let Some(t) = &o.test_title {
        start["test_title"] = json!(t);
        start["test_allow"] = json!(proxy.test);
    }
    proxy.log(start);
    // as the internet broker: a crash shows as Died (its relays end with it, so there is
    // nothing to cut, but the controller can tell)
    write_broker_state(&dir, "running");
    let nonce = match broker_started(&dir, &o.socket) {
        Ok(n) => n,
        Err(e) => {
            write_broker_state(&dir, "stopped");
            return Err(e);
        }
    };
    // bound only after the record, as the internet broker
    let bound = match bind_listener(&o.socket) {
        Ok(b) => Arc::new(Mutex::new(b)),
        Err(e) => {
            write_broker_state(&dir, "stopped");
            return Err(e);
        }
    };
    // Exit when the environment goes, or its wineserver (its socket next to ours): twice in a
    // row after it was seen, or four times in a row if it never came (a launch that failed).
    // A socket the guest took away is bound again.
    let (sock, env) = (o.socket.clone(), o.env_dir.clone());
    let server_socket = sock.with_file_name("socket");
    let (p2, b2, d2) = (proxy.clone(), bound.clone(), dir.clone());
    let stopping = Arc::new(AtomicBool::new(false));
    let s2 = stopping.clone();
    // The proxy process ends itself from this thread. In the unit tests the proxy runs on a
    // thread of the test binary: ending the process there ended the whole test run with status
    // 0 and no summary, 15 s after the proxy test removed its directory.
    let exit = |code| {
        if cfg!(test) {
            return;
        }
        std::process::exit(code)
    };
    let watchdog = std::thread::Builder::new()
        .name("watchdog".into())
        .spawn(move || {
            let (mut seen, mut absent, mut tick) = (false, 0u32, 0u32);
            let mut rebind_errors = 0u64;
            let log = |mut v: Value| {
                v["ts_ms"] = json!(now_ms());
                p2.log(v);
            };
            loop {
                std::thread::sleep(Duration::from_secs(1));
                tick += 1;
                let gone = if stop_requested(&d2, &nonce) {
                    Some("the controller asked it to stop")
                } else {
                    keep_bound(&b2, &sock, &env, &mut rebind_errors, &log);
                    if tick % 15 != 0 {
                        continue;
                    }
                    if !env.exists() {
                        Some("environment gone")
                    } else {
                        if server_socket.exists() {
                            (seen, absent) = (true, 0);
                        } else {
                            absent += 1;
                        }
                        (absent >= if seen { 2 } else { 4 })
                            .then_some("the environment's wineserver is gone")
                    }
                };
                if let Some(reason) = gone {
                    log(json!({"event": "stop", "reason": reason}));
                    s2.store(true, Ordering::Relaxed);
                    write_broker_state(&d2, "stopped");
                    remove_if_ours(&b2, &sock);
                    exit(0);
                    return;
                }
            }
        })?;
    let r = accept_loop(
        &bound,
        &|| stopping.load(Ordering::Relaxed),
        &|s| {
            let p = proxy.clone();
            std::thread::Builder::new()
                .name("request".into())
                .spawn(move || p.handle(s))
                .map(|_| ())
        },
        &|mut v| {
            v["ts_ms"] = json!(now_ms());
            proxy.log(v);
        },
    );
    if r.is_err() {
        write_broker_state(&dir, "stopped");
    } else {
        // as in serve_internet: the lock is held until the watchdog has written "stopped"
        join_watchdog(watchdog);
    }
    r
}

/// The proxy socket path for an environment whose wineserver directory is `server_dir`.
pub fn socket_path(server_dir: &Path) -> PathBuf {
    server_dir.join(SOCKET_NAME)
}

/// True if a proxy answers on `socket`.
///
/// macOS refuses a connection both when nobody listens and when the listener's queue is full, so a
/// refusal is asked again for a moment.
pub fn proxy_alive(socket: &Path) -> bool {
    for _ in 0..10 {
        match UnixStream::connect(socket) {
            Ok(_) => return true,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return false,
        }
    }
    false
}

/// Return this environment's running broker socket if its own broker is already running and
/// serving `server_dir`; never creates files or starts a broker.
pub fn running_proxy(logdir: &Path, server_dir: &Path) -> Option<PathBuf> {
    let socket = socket_path(server_dir);
    if broker_state(logdir) == BrokerState::Running
        && broker_socket(logdir).as_deref() == Some(socket.as_path())
        && proxy_alive(&socket)
    {
        Some(socket)
    } else {
        None
    }
}

/// Start the environment's proxy unless one answers already; returns its socket path.
/// The proxy is this controller binary (a stable copy under `<home>/libexec`), detached in
/// its own session so it outlives a one-shot `vmmate call`; it exits by itself when its
/// socket or the environment goes.
/// A running broker serves the test hosts it started with (recorded beside its log): one whose
/// title differs from this launch's (the switch went off, or on) is stopped first, so it never
/// outlives them. False when it runs on and would not stop.
/// The same holds for [`BLIZZARD_GAME_FILE`] and [`REVOCATION_OFF_FILE`]: a broker started with
/// the other switch state stops.
fn stop_stale_test_broker(
    logdir: &Path,
    test_title: Option<&str>,
    blizzard_game: bool,
    revocation: bool,
) -> bool {
    let theirs = std::fs::read_to_string(logdir.join(TEST_TITLE_FILE)).ok();
    let game = logdir.join(BLIZZARD_GAME_FILE).exists();
    let off = logdir.join(REVOCATION_OFF_FILE).exists();
    (theirs.as_deref() == test_title && game == blizzard_game && off != revocation)
        || broker_state(logdir) != BrokerState::Running
        || stop_broker(logdir, Duration::from_secs(5))
}

pub fn ensure_proxy(
    home: &Path,
    env_dir: &Path,
    server_dir: &Path,
    log: &Path,
    mode: Mode,
    policy: Option<&Path>,
    test_title: Option<&str>,
) -> crate::error::Result<PathBuf> {
    use crate::error::Error;
    let socket = socket_path(server_dir);
    let logdir = log.parent().unwrap_or(home);
    let recorded = logdir.join(TEST_TITLE_FILE);
    let game = mode == Mode::Battlenet && blizzard_game_switch();
    let revocation = mode == Mode::Internet || revocation_switch();
    if !stop_stale_test_broker(logdir, test_title, game, revocation) {
        return Err(Error::io(
            "egress proxy",
            io::Error::other("the environment's broker serves other test hosts and did not stop"),
        ));
    }
    // A proxy answering on the socket is reused only when it is this environment's own broker
    // (its log directory's, serving this socket). Another one there (a stale broker of a drive
    // that had the same dev_t and prefix inode) is refused: its mode, internet policy
    // and test hosts are another environment's.
    if proxy_alive(&socket) {
        // a broker that took its lock records its socket at once: a short wait for the record,
        // never a reuse without it
        let t = Instant::now();
        loop {
            let running = broker_state(logdir) == BrokerState::Running;
            match broker_socket(logdir) {
                Some(p) if running && p == socket => return Ok(socket),
                None if running && t.elapsed() < Duration::from_secs(1) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => break,
            }
        }
        return Err(Error::io(
            "egress proxy",
            io::Error::other(format!(
                "a proxy that is not this environment's answers on {}; stop it (or env_destroy its environment) and launch again",
                socket.display()
            )),
        ));
    }
    // a broker that runs binds its socket again within a second when the guest took it away
    let wait_for_running = || {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            if proxy_alive(&socket) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    };
    if broker_state(logdir) == BrokerState::Running {
        // A broker that serves this socket (or did not record one) binds it again within a
        // second; one that serves another server directory (the prefix was re-cloned: an
        // env_reset) or does not answer is asked to stop, and a new one starts (fix-r14).
        let theirs = broker_socket(logdir);
        if theirs.as_deref().is_none_or(|p| p == socket) && wait_for_running() {
            return Ok(socket);
        }
        if !stop_broker(logdir, Duration::from_secs(5)) {
            return Err(Error::io(
                "egress proxy",
                io::Error::other(
                    "the environment's broker runs but does not answer, and did not stop when asked",
                ),
            ));
        }
    }
    // Wine accepts a server directory that exists, is ours and is 0700 (as it makes it); made
    // and checked without following a link (the guest can write the server dir's parent's
    // entries for its own server only, never replace it: env::ensure_private_dir).
    crate::env::ensure_wine_tmp_root()?;
    // SAFETY: getuid has no preconditions and cannot fail.
    crate::env::ensure_private_dir(server_dir, unsafe { libc::getuid() })?;
    std::fs::create_dir_all(logdir).map_err(|e| Error::io_path("create", logdir, e))?;
    let exe = crate::envhost::host_exe().ok_or_else(|| {
        Error::InvalidArgument(
            "an egress environment needs the vmmate binary (its proxy is `vmmate __egress-proxy`)"
                .into(),
        )
    })?;
    let exe = crate::envhost::install_copy(home, exe)?;
    let err = File::create(logdir.join("proxy.err"))
        .map_err(|e| Error::io_path("create", &logdir.join("proxy.err"), e))?;
    #[allow(
        clippy::disallowed_methods,
        reason = "the controller's own proxy, outside every sandbox by design (steam.md); no guest input on its command line"
    )]
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg(PROXY_ARG)
        .arg("--socket")
        .arg(&socket)
        .arg("--log")
        .arg(log)
        .arg("--env-dir")
        .arg(crate::policy::real_path(env_dir))
        .arg("--mode")
        .arg(mode.name());
    if let Some(p) = policy {
        cmd.arg("--policy").arg(p);
    }
    match test_title {
        Some(t) => {
            cmd.arg("--test-title").arg(t);
            std::fs::write(&recorded, t).map_err(|e| Error::io_path("write", &recorded, e))?;
        }
        None => {
            let _ = std::fs::remove_file(&recorded);
        }
    }
    let game_file = logdir.join(BLIZZARD_GAME_FILE);
    if game {
        cmd.arg("--blizzard-game").arg("1");
        std::fs::write(&game_file, "1").map_err(|e| Error::io_path("write", &game_file, e))?;
    } else {
        let _ = std::fs::remove_file(&game_file);
    }
    let off_file = logdir.join(REVOCATION_OFF_FILE);
    if revocation {
        let _ = std::fs::remove_file(&off_file);
    } else {
        cmd.arg("--revocation-hosts").arg("0");
        std::fs::write(&off_file, "0").map_err(|e| Error::io_path("write", &off_file, e))?;
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(err);
    // A new session, and no privacy (TCC) rights of the launcher: the proxy serves guest
    // traffic, so a compromise of it must not gain them (crate::policy::disclaim_exec).
    let argv = crate::policy::command_argv(&cmd);
    crate::policy::disclaim_exec(&mut cmd, &exe, &argv, &crate::policy::inherited_env(), true);
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::io_path("start egress proxy", &exe, e))?;
    let t = Instant::now();
    while !proxy_alive(&socket) {
        if let Ok(Some(st)) = child.try_wait() {
            // another broker took the environment meanwhile: its socket comes
            if st.code() == Some(EXIT_ANOTHER) && wait_for_running() {
                return Ok(socket);
            }
            return Err(Error::io(
                "egress proxy",
                io::Error::other(format!(
                    "exited at start ({st}); see {}",
                    logdir.join("proxy.err").display()
                )),
            ));
        }
        if t.elapsed() > Duration::from_secs(5) {
            return Err(Error::io(
                "egress proxy",
                io::Error::other("did not start in 5 s"),
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Reap it whenever it ends (a long-running controller must not collect zombies).
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guarded(input: &str) -> (String, Option<String>) {
        let bytes = input.as_bytes().to_vec();
        let split = bytes.len().min(7);
        let (first, rest) = (bytes[..split].to_vec(), bytes[split..].to_vec());
        let mut out = Vec::new();
        let (n, why, _) = guard_http(
            EPIC_HOSTS,
            false,
            None,
            80,
            std::io::Cursor::new(rest),
            &mut out,
            first,
        );
        assert_eq!(n as usize, out.len());
        (String::from_utf8(out).unwrap(), why)
    }

    #[test]
    fn keep_alive_request_to_a_test_host_is_flagged() {
        let list = ["steampowered.com", "activation.test.example"];
        let base: &[&str] = &["steampowered.com"];
        let run = |input: &str, base: Option<&[&str]>| {
            let mut out = Vec::new();
            let (_, why, hit) = guard_http(
                &list,
                false,
                base,
                80,
                std::io::Cursor::new(input.as_bytes().to_vec()),
                &mut out,
                Vec::new(),
            );
            assert_eq!(why, None);
            hit
        };
        let valve = "GET / HTTP/1.1\r\nHost: store.steampowered.com\r\n\r\n";
        let test = "GET / HTTP/1.1\r\nHost: activation.test.example\r\n\r\n";
        assert!(!run(valve, Some(base)), "Valve only: not flagged");
        assert!(
            run(&format!("{valve}{test}"), Some(base)),
            "second request on the connection"
        );
        assert!(
            !run(&format!("{valve}{test}"), None),
            "no test hosts: nothing to flag"
        );
    }

    const OK_REQ: &str = "GET /a HTTP/1.1\r\nHost: epicgames-download1.akamaized.net\r\n\r\n";

    #[test]
    fn http_guard_refuses_a_second_request_for_another_host() {
        let evil = "GET /b HTTP/1.1\r\nHost: anything-on-akamai.example\r\n\r\n";
        let (out, why) = guarded(&format!("{OK_REQ}{evil}"));
        assert_eq!(out, OK_REQ);
        assert!(why.unwrap().starts_with("request 1: host"));
        // two allowed requests on one connection pass whole
        let (out, why) = guarded(&format!("{OK_REQ}{OK_REQ}"));
        assert_eq!(out, format!("{OK_REQ}{OK_REQ}"));
        assert_eq!(why, None);
    }

    #[test]
    fn http_guard_checks_absolute_form_targets() {
        let (out, why) = guarded(
            "GET http://other.example/x HTTP/1.1\r\nHost: epicgames-download1.akamaized.net\r\n\r\n",
        );
        assert_eq!(out, "");
        assert!(why.unwrap().contains("target host"));
        // an allowed target naming another allowed host than Host is refused as well
        let (out, why) = guarded(
            "GET http://www.epicgames.com/ HTTP/1.1\r\nHost: epicgames-download1.akamaized.net\r\n\r\n",
        );
        assert_eq!(out, "");
        assert!(why.unwrap().contains("is not the Host header's"));
        let same = "GET http://EPICGAMES-download1.akamaized.net:80/x HTTP/1.1\r\nHost: epicgames-download1.akamaized.net\r\n\r\n";
        assert_eq!(guarded(same), (same.to_string(), None));
        let (_, why) =
            guarded("GET http://x@epicgames.com/ HTTP/1.1\r\nHost: epicgames.com\r\n\r\n");
        assert!(why.unwrap().contains("userinfo"));
    }

    #[test]
    fn http_guard_forwards_bodies_without_reading_them_as_requests() {
        let smuggled = "GET /x HTTP/1.1\r\nHost: evil.example\r\n\r\n";
        let post = format!(
            "POST /p HTTP/1.1\r\nHost: epicgames.com\r\nContent-Length: {}\r\n\r\n{smuggled}",
            smuggled.len()
        );
        let (out, why) = guarded(&format!("{post}{OK_REQ}"));
        assert_eq!(out, format!("{post}{OK_REQ}"));
        assert_eq!(why, None);
        let chunked = "POST /c HTTP/1.1\r\nHost: epicgames.com\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let evil = "GET / HTTP/1.1\r\nHost: evil.example\r\n\r\n";
        let (out, why) = guarded(&format!("{chunked}{evil}"));
        assert_eq!(out, chunked);
        assert!(why.unwrap().starts_with("request 1:"));
        // chunk extensions and trailer fields are refused (launchers send neither)
        for bad in [
            "POST /c HTTP/1.1\r\nHost: epicgames.com\r\nTransfer-Encoding: chunked\r\n\r\n5;x=y\r\nhello\r\n0\r\n\r\n",
            "POST /c HTTP/1.1\r\nHost: epicgames.com\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-T: 1\r\n\r\n",
        ] {
            let (_, why) = guarded(bad);
            assert!(why.is_some(), "{bad:?}");
        }
    }

    #[test]
    fn http_guard_refuses_ambiguous_requests() {
        for bad in [
            "CONNECT epicgames.com:443 HTTP/1.1\r\nHost: epicgames.com\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: epicgames.com\r\nHost: evil.example\r\n\r\n",
            "GET / HTTP/1.1\r\n\r\n",
            "GET / HTTP/1.1\r\nHost : epicgames.com\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: epicgames.com\r\n X: folded\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: epicgames.com\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: epicgames.com\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: epicgames.com\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: epicgames.com\r\nUpgrade: websocket\r\n\r\n",
            "GET / HTTP/2.0\r\nHost: epicgames.com\r\n\r\n",
        ] {
            let (out, why) = guarded(bad);
            assert_eq!(out, "", "{bad:?}");
            assert!(why.is_some(), "{bad:?}");
        }
    }

    #[test]
    fn dns_answers_keep_public_ipv4_only() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        let bad = [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "169.254.169.254",
            "224.0.0.251",
            "255.255.255.255",
            "0.0.0.0",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.0.1",
            "::ffff:169.254.169.254",
            "::ffff:0.0.0.0",
        ];
        let (ok, dropped) = public_v4_answers(bad.iter().map(|s| ip(s)).collect(), &[]);
        assert!(ok.is_empty(), "{ok:?}");
        assert_eq!(dropped.len(), bad.len());
        let (ok, dropped) = public_v4_answers(
            vec![
                ip("93.184.216.34"),
                ip("::ffff:93.184.216.34"),
                ip("2606:2800:220:1::1"),
                ip("23.45.67.89"),
            ],
            &[],
        );
        assert_eq!(
            ok,
            vec![
                "93.184.216.34".parse::<Ipv4Addr>().unwrap(),
                "23.45.67.89".parse().unwrap()
            ]
        );
        assert!(dropped.is_empty());
        // this Mac's own public address (a network without NAT) is dropped as well
        let (ok, dropped) = public_v4_answers(
            vec![ip("93.184.216.34"), ip("23.45.67.89")],
            &[ip("::ffff:23.45.67.89")],
        );
        assert_eq!(ok, vec!["93.184.216.34".parse::<Ipv4Addr>().unwrap()]);
        assert_eq!(dropped, vec!["23.45.67.89".to_string()]);
    }

    #[test]
    fn http_guard_refuses_bare_cr_lf_and_ctl_desyncs() {
        let smuggled = "GET /x HTTP/1.1\r\nHost: evil.example\r\n\r\n";
        // trailer ended by a bare LF on an LF-tolerant edge
        let trailer = format!(
            "POST /c HTTP/1.1\r\nHost: epicgames.com\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX: a\n\r\n{smuggled}"
        );
        // chunk extension with a bare LF ("funky chunks")
        let funky = format!(
            "POST /c HTTP/1.1\r\nHost: epicgames.com\r\nTransfer-Encoding: chunked\r\n\r\n{:x};\n AAAA\r\n0\r\n\r\n{smuggled}\r\n0\r\n\r\n",
            smuggled.len()
        );
        // CL.TE through a bare LF in a header value
        let clte = format!(
            "POST /p HTTP/1.1\r\nHost: epicgames.com\r\nX: a\nTransfer-Encoding: chunked\r\nContent-Length: {}\r\n\r\n{smuggled}",
            smuggled.len()
        );
        // a second Host through a bare LF or a bare CR
        let lf_host = "GET / HTTP/1.1\r\nHost: epicgames.com\r\nX: a\nHost: evil.example\r\n\r\n";
        let cr_host = "GET / HTTP/1.1\r\nHost: epicgames.com\r\nX: a\rHost: evil.example\r\n\r\n";
        // a vertical tab in a header name
        let vt = format!(
            "POST /p HTTP/1.1\r\nHost: epicgames.com\r\nTransfer-Encoding\x0b: chunked\r\nContent-Length: {}\r\n\r\n{smuggled}",
            smuggled.len()
        );
        for (name, input) in [
            ("trailer", trailer.as_str()),
            ("funky", funky.as_str()),
            ("clte", clte.as_str()),
            ("lf_host", lf_host),
            ("cr_host", cr_host),
            ("vt", vt.as_str()),
        ] {
            let (out, why) = guarded(input);
            assert!(why.is_some(), "{name}: not refused");
            assert!(
                !out.contains("evil.example"),
                "{name}: smuggled request forwarded: {out:?}"
            );
        }
        // a chunk size an edge could truncate to 32 bits, and one over the cap
        for size in ["100000005", "4000001"] {
            let req = format!(
                "POST /c HTTP/1.1\r\nHost: epicgames.com\r\nTransfer-Encoding: chunked\r\n\r\n{size}\r\n"
            );
            let (out, why) = guarded(&req);
            assert!(why.unwrap().contains("bad chunk size"), "{size}");
            assert!(!out.contains(size), "{size}");
        }
        let (_, why) = guarded(&format!(
            "POST /p HTTP/1.1\r\nHost: epicgames.com\r\nContent-Length: {}\r\n\r\n",
            (1u64 << 32) + 5
        ));
        assert!(why.unwrap().contains("over the guard's limit"));
        // Transfer-Encoding on HTTP/1.0 is faulty framing
        let (out, why) = guarded(
            "POST /c HTTP/1.0\r\nHost: epicgames.com\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        );
        assert_eq!((out.as_str(), why.is_some()), ("", true));
    }

    #[test]
    fn http_guard_refuses_expect_and_bodies_on_safe_methods() {
        for bad in [
            "POST /p HTTP/1.1\r\nHost: epicgames.com\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\nhi",
            "GET / HTTP/1.1\r\nHost: epicgames.com\r\nContent-Length: 2\r\n\r\nhi",
            "HEAD / HTTP/1.1\r\nHost: epicgames.com\r\nContent-Length: 2\r\n\r\nhi",
            "OPTIONS / HTTP/1.1\r\nHost: epicgames.com\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            "DELETE / HTTP/1.1\r\nHost: epicgames.com\r\nContent-Length: 2\r\n\r\nhi",
        ] {
            let (out, why) = guarded(bad);
            assert_eq!(out, "", "{bad:?}");
            assert!(why.is_some(), "{bad:?}");
        }
        // underscore spellings of framing headers (L12)
        for bad in [
            "POST /p HTTP/1.1\r\nHost: epicgames.com\r\nTransfer_Encoding: chunked\r\nContent-Length: 2\r\n\r\nhi",
            "POST /p HTTP/1.1\r\nHost: epicgames.com\r\nContent_Length: 2\r\n\r\nhi",
        ] {
            let (out, why) = guarded(bad);
            assert_eq!(out, "", "{bad:?}");
            assert!(why.unwrap().contains("underscores"), "{bad:?}");
        }
        // an empty body on GET stays fine
        let ok = "GET / HTTP/1.1\r\nHost: epicgames.com\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(guarded(ok), (ok.to_string(), None));
    }

    /// Found by the egress-land fuzz pass (2026-11-05): HTAB inside the request target, and a
    /// complete header block over HTTP_HEAD_MAX that arrives in one read.
    #[test]
    fn http_guard_refuses_htab_targets_and_oversized_heads() {
        for bad in [
            "GET http://\t\tepicgames.com/ HTTP/1.1\r\nHost: epicgames.com\r\n\r\n",
            "GET /a\thttp://evil.example/ HTTP/1.1\r\nHost: epicgames.com\r\n\r\n",
        ] {
            let (out, why) = guarded(bad);
            assert_eq!(out, "", "{bad:?}");
            assert!(why.unwrap().contains("HTAB"), "{bad:?}");
        }
        let big = format!(
            "GET / HTTP/1.1\r\nHost: epicgames.com\r\nX: {}\r\n\r\n",
            "a".repeat(HTTP_HEAD_MAX)
        );
        let mut out = Vec::new();
        let (_, why, _) = guard_http(
            EPIC_HOSTS,
            false,
            None,
            80,
            std::io::Cursor::new(Vec::new()),
            &mut out,
            big.into_bytes(),
        );
        assert!(out.is_empty());
        assert!(why.unwrap().contains("over 16 KiB"));
        // a value with HTAB stays fine
        let ok = "GET / HTTP/1.1\r\nHost: epicgames.com\r\nX: a\tb\r\n\r\n";
        assert_eq!(guarded(ok), (ok.to_string(), None));
    }

    #[test]
    fn allowlist_matches_whole_labels_only() {
        let l = STEAM_HOSTS;
        assert_eq!(
            host_allowed(l, "api.steampowered.com").as_deref(),
            Some("api.steampowered.com")
        );
        assert!(host_allowed(l, "STEAMPOWERED.COM.").is_some());
        assert!(host_allowed(l, "cmp1-fra1.steamserver.net").is_some());
        assert!(host_allowed(l, "steamcdn-a.akamaihd.net").is_some());
        // Lookalikes and generic CDNs are refused.
        assert!(host_allowed(l, "evilsteampowered.com").is_none());
        assert!(host_allowed(l, "steampowered.com.evil.net").is_none());
        assert!(host_allowed(l, "a248.e.akamaihd.net").is_none());
        assert!(host_allowed(l, "example.com").is_none());
        assert!(host_allowed(l, "www.google.com").is_none());
        assert!(host_allowed(l, "steam powered.com").is_none());
        assert!(host_allowed(l, "").is_none());
        // Crash-dump uploads are refused although steampowered.com is allowed.
        assert!(host_allowed(l, "crash.steampowered.com").is_none());
        assert!(host_allowed(l, "api.steampowered.com").is_some());
    }

    fn client_hello(name: Option<&str>) -> Vec<u8> {
        let mut ext = Vec::new();
        if let Some(n) = name {
            let n = n.as_bytes();
            let mut sn = vec![0u8];
            sn.extend((n.len() as u16).to_be_bytes());
            sn.extend(n);
            let mut list = (sn.len() as u16).to_be_bytes().to_vec();
            list.extend(sn);
            ext.extend(0u16.to_be_bytes());
            ext.extend((list.len() as u16).to_be_bytes());
            ext.extend(list);
        }
        // An unrelated extension first-or-after does not matter: add one after.
        ext.extend(10u16.to_be_bytes());
        ext.extend(2u16.to_be_bytes());
        ext.extend([0, 0]);
        let mut body = vec![3, 3];
        body.extend([7u8; 32]);
        body.push(0); // session id
        body.extend(2u16.to_be_bytes());
        body.extend([0x13, 0x01]);
        body.extend([1, 0]); // compression
        body.extend((ext.len() as u16).to_be_bytes());
        body.extend(ext);
        let mut hs = vec![1];
        hs.extend(&(body.len() as u32).to_be_bytes()[1..]);
        hs.extend(body);
        let mut rec = vec![0x16, 3, 1];
        rec.extend((hs.len() as u16).to_be_bytes());
        rec.extend(hs);
        rec
    }

    #[test]
    fn tls_sni_is_read_and_checked() {
        let ch = client_hello(Some("store.steampowered.com"));
        assert_eq!(classify(&ch), Claim::Tls("store.steampowered.com".into()));
        assert_eq!(classify(&ch[..20]), Claim::Incomplete);
        assert!(verdict(STEAM_HOSTS, &classify(&ch), 443).is_ok());
        let bad = client_hello(Some("example.com"));
        assert!(verdict(STEAM_HOSTS, &classify(&bad), 443).is_err());
        let none = client_hello(None);
        assert_eq!(classify(&none), Claim::TlsNoName);
        assert!(verdict(STEAM_HOSTS, &classify(&none), 443).is_err());
        // 0x16 that is not a well-formed ClientHello is raw, never nameless TLS
        let rec = |v: u8, body: &[u8]| {
            let mut r = vec![0x16, v, 1];
            r.extend((body.len() as u16).to_be_bytes());
            r.extend(body);
            r
        };
        assert_eq!(classify(&[0x16, 0, 0, 0, 0]), Claim::Raw);
        assert_eq!(classify(&rec(3, &[])), Claim::Raw);
        assert_eq!(
            classify(&rec(3, &[9, 0, 0, 1, 0])),
            Claim::Raw,
            "not a ClientHello"
        );
        assert_eq!(
            classify(&rec(3, &[1, 0, 0, 40, 3, 3])),
            Claim::Raw,
            "truncated"
        );
        assert_eq!(classify(&rec(2, &none[5..])), Claim::Raw, "not TLS 1.x");
        let mut cut_ext = none.clone();
        let n = cut_ext.len();
        cut_ext[n - 3] = 9; // the last extension's length runs past the record
        assert_eq!(classify(&cut_ext), Claim::Raw);
        // Garbage that starts like a handshake never panics.
        for n in 0..ch.len() {
            let _ = classify(&ch[..n]);
        }
        let mut mangled = ch.clone();
        mangled[9] = 0xff;
        let _ = classify(&mangled);
    }

    #[test]
    fn http_host_is_read_and_checked() {
        let r = b"GET /depot/1/chunk HTTP/1.1\r\nHost: cache1-fra1.steamcontent.com:80\r\nUser-Agent: Valve\r\n\r\n";
        assert_eq!(
            classify(r),
            Claim::Http("cache1-fra1.steamcontent.com".into())
        );
        assert!(verdict(STEAM_HOSTS, &classify(r), 80).is_ok());
        let e = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";
        assert!(verdict(STEAM_HOSTS, &classify(e), 80).is_err());
        assert_eq!(classify(b"GET / HTTP/1.1\r\nHost: x"), Claim::Incomplete);
        assert_eq!(classify(b"GE"), Claim::Incomplete);
        assert_eq!(classify(b"\r\n\r\nGET"), Claim::Raw);
        assert_eq!(classify(b"GET / HTTP/1.0\r\n\r\n"), Claim::HttpNoHost);
    }

    #[test]
    fn raw_traffic_only_on_cm_ports() {
        assert!(verdict(STEAM_HOSTS, &Claim::Raw, 27017).is_ok());
        assert!(verdict(STEAM_HOSTS, &Claim::Raw, 443).is_err());
        assert!(verdict(STEAM_HOSTS, &Claim::Raw, 22).is_err());
        assert!(verdict(STEAM_HOSTS, &Claim::Incomplete, 27017).is_err());
        assert!(steam_port_allowed(443) && steam_port_allowed(27030));
        assert!(!steam_port_allowed(22) && !steam_port_allowed(8080) && !steam_port_allowed(53));
    }

    #[test]
    fn modes() {
        assert_eq!(Mode::parse("steam"), Some(Mode::Steam));
        assert_eq!(Mode::parse("all"), None);
        assert_eq!(Mode::parse(""), None);
    }

    /// Each launcher's environment reaches its own vendor's hosts, over
    /// HTTP(S) only; another vendor's hosts, Valve's, third parties and raw traffic stay blocked.
    #[test]
    fn vendor_modes_reach_their_vendor_only() {
        for m in ALLOWLIST_MODES {
            assert_eq!(Mode::parse(m.name()), Some(*m), "{m:?} round-trips");
            assert!(!m.hosts().is_empty());
        }
        let tls = |h: &str| Claim::Tls(h.to_string());
        assert!(
            mode_verdict(
                Mode::Epic,
                &tls("launcher-public-service-prod06.ol.epicgames.com"),
                443
            )
            .is_ok()
        );
        assert!(mode_verdict(Mode::Gog, &tls("auth.gog.com"), 443).is_ok());
        assert!(mode_verdict(Mode::Ubisoft, &tls("public-ubiservices.ubi.com"), 443).is_ok());
        assert!(mode_verdict(Mode::Battlenet, &tls("eu.battle.net"), 443).is_ok());
        assert!(mode_verdict(Mode::Ea, &tls("origin-a.akamaihd.net"), 443).is_ok());
        assert!(mode_verdict(Mode::Ea, &tls("eaaccounts.akamaized.net"), 443).is_ok());
        assert!(mode_verdict(Mode::Rockstar, &tls("signin.rockstargames.com"), 443).is_ok());
        assert!(
            mode_verdict(
                Mode::Rockstar,
                &tls("gamedownloads-rockstargames-com.akamaized.net"),
                443
            )
            .is_ok()
        );
        assert!(mode_verdict(Mode::Rockstar, &tls("other.akamaized.net"), 443).is_err());
        assert!(mode_verdict(Mode::Rockstar, &tls("s.rsg.sc"), 443).is_ok());
        assert!(mode_verdict(Mode::Rockstar, &tls("rsg.sc"), 443).is_err());
        assert!(mode_verdict(Mode::Rockstar, &tls("evil.rsg.sc"), 443).is_err());
        assert!(mode_verdict(Mode::Epic, &tls("s.rsg.sc"), 443).is_err());
        assert!(mode_verdict(Mode::Rockstar, &tls("www.recaptcha.net"), 443).is_ok());
        assert!(mode_verdict(Mode::Rockstar, &tls("www.gstatic.com"), 443).is_err());
        assert!(mode_verdict(Mode::Rockstar, &tls("cdn.cookielaw.org"), 443).is_err());
        assert!(mode_verdict(Mode::Epic, &tls("www.recaptcha.net"), 443).is_err());
        // blocked: another vendor, Valve, third parties, look-alikes, generic CDNs, raw traffic
        assert!(mode_verdict(Mode::Epic, &tls("store.steampowered.com"), 443).is_err());
        assert!(mode_verdict(Mode::Epic, &tls("www.gog.com"), 443).is_err());
        assert!(mode_verdict(Mode::Gog, &tls("www.google-analytics.com"), 443).is_err());
        assert!(mode_verdict(Mode::Ea, &tls("evil-origin-a.akamaihd.net"), 443).is_err());
        assert!(mode_verdict(Mode::Ea, &tls("other.akamaihd.net"), 443).is_err());
        assert!(mode_verdict(Mode::Ubisoft, &tls("ubi.com.attacker.net"), 443).is_err());
        assert!(mode_verdict(Mode::Ubisoft, &tls("ocsp.digicert.com"), 443).is_err());
        assert!(mode_verdict(Mode::Ubisoft, &Claim::Raw, 443).is_err());
        assert!(
            mode_verdict(Mode::Steam, &Claim::Raw, 27017).is_ok(),
            "Steam keeps its CM protocol"
        );
        assert!(mode_verdict(Mode::Epic, &Claim::TlsNoName, 443).is_err());
    }

    /// Wukong's Denuvo hosts are refused (lookup and connection) unless the
    /// run opted in (a Steam environment of wukong-bench with the switch on), and in an opted-in run
    /// they are reached only by their exact names and only as TLS on 443. The proxy looks names up
    /// with the mode's list or test_host, and decides connections with run_verdict.
    #[test]
    fn wukong_denuvo_hosts_refused_without_the_opt_in() {
        let wukong = [
            "srv01.codefusion.technology",
            "srv02.codefusion.technology",
            "srv03.antitamper.net",
        ];
        let gamesci = [
            "gssdk1.heishenhua.com",
            "gssdk2.heishenhua.com",
            "st2.heishenhua.com",
            "gssdk2.gamesci.com.cn",
            "st2.gamesci.com.cn",
        ];
        let test = |mode: Mode, title: Option<&str>, switch: bool| -> Vec<&'static str> {
            title
                .and_then(|t| test_hosts(mode, t, switch))
                .unwrap_or_default()
        };
        let looks_up = |mode: Mode, t: &[&str], h: &str| {
            host_allowed(mode.hosts(), h)
                .or_else(|| test_host(t, h))
                .is_some()
        };
        let tls = |t: &[&str], h: &str| {
            looks_up(Mode::Steam, t, h)
                && run_verdict(
                    Mode::Steam,
                    t,
                    REVOCATION_HOSTS,
                    &Claim::Tls(h.into()),
                    443,
                    h,
                    h,
                )
                .is_ok()
        };
        let opted = test(Mode::Steam, Some("wukong-bench"), true);
        assert_eq!(opted, [&wukong[..], &gamesci[..]].concat());
        let opted = &opted[..];
        for h in wukong.into_iter().chain(gamesci) {
            assert!(tls(opted, h), "{h}: the opted-in run reaches it");
            assert!(
                !tls(&test(Mode::Steam, None, true), h),
                "{h}: no test title"
            );
            assert!(
                !tls(&test(Mode::Steam, Some("wukong-bench"), false), h),
                "{h}: switch off (the default)"
            );
            for other in [
                "stellarblade-demo",
                "wukong-bench-dx11",
                "tf2",
                "WUKONG-BENCH",
            ] {
                assert!(
                    !tls(&test(Mode::Steam, Some(other), true), h),
                    "{h}: another title ({other})"
                );
            }
            for m in ALLOWLIST_MODES.iter().filter(|m| **m != Mode::Steam) {
                assert!(
                    !looks_up(*m, &test(*m, Some("wukong-bench"), true), h),
                    "{h}: {} environment",
                    m.name()
                );
            }
            // W2, in the opted-in run: TLS on 443 only, by name
            for (claim, port) in [
                (Claim::Http(h.into()), 80),
                (Claim::Http(h.into()), 443),
                (Claim::Tls(h.into()), 80),
                (Claim::Tls(h.into()), 8443),
                (Claim::Raw, 27017),
                (Claim::TlsNoName, 443),
            ] {
                assert!(
                    run_verdict(Mode::Steam, opted, REVOCATION_HOSTS, &claim, port, h, h).is_err(),
                    "{h}: {claim:?} on {port}"
                );
            }
        }
        // W1: the names only, never their subdomains, parent domains or a look-alike
        for h in [
            "x.srv01.codefusion.technology",
            "srv01.srv02.codefusion.technology",
            "codefusion.technology",
            "antitamper.net",
            "srv04.antitamper.net",
            "srv01.codefusion.technology.example",
            "srv01-codefusion.technology",
            "heishenhua.com",
            "gssdk3.heishenhua.com",
            "x.gssdk1.heishenhua.com",
            "gamesci.com.cn",
            "gssdk1.gamesci.com.cn",
            "st2.heishenhua.com.cn",
        ] {
            assert!(!looks_up(Mode::Steam, opted, h), "{h}: lookup");
            assert!(!tls(opted, h), "{h}: connection");
        }
        // the mode's own hosts keep their rules in an opted-in run
        let steam = |claim: Claim, port: u16, ip_for: &str| {
            run_verdict(
                Mode::Steam,
                opted,
                REVOCATION_HOSTS,
                &claim,
                port,
                ip_for,
                ip_for,
            )
            .is_ok()
        };
        assert!(steam(
            Claim::Http("steampowered.com".into()),
            80,
            "steampowered.com"
        ));
        assert!(steam(Claim::Raw, 27017, "cm.steampowered.com"));
        // an address looked up for a test host: TLS on 443 only, whatever the claim names
        let front = |claim: Claim, port: u16| {
            run_verdict(
                Mode::Steam,
                opted,
                REVOCATION_HOSTS,
                &claim,
                port,
                "",
                wukong[0],
            )
            .is_ok()
        };
        assert!(!front(Claim::Http("steampowered.com".into()), 80));
        assert!(!front(Claim::Http("steampowered.com".into()), 443));
        assert!(!front(Claim::Raw, 27017));
        assert!(front(Claim::Tls("steampowered.com".into()), 443));
        assert!(front(Claim::Tls(wukong[0].into()), 443));
        assert!(
            tls(opted, "SRV01.CODEFUSION.TECHNOLOGY."),
            "case and a trailing dot"
        );
    }

    #[test]
    fn revocation_hosts_plain_http_on_80_in_every_allowlist_mode() {
        assert_eq!(REVOCATION_HOSTS.len(), 22);
        assert!(
            revocation_list(Mode::Internet, true).is_empty(),
            "internet mode"
        );
        let ok = |m: Mode, claim: &Claim, port: u16, ip_for: &str| {
            run_verdict(m, &[], REVOCATION_HOSTS, claim, port, ip_for, ip_for).is_ok()
        };
        for m in ALLOWLIST_MODES {
            let valve = m.hosts()[0];
            for h in REVOCATION_HOSTS {
                assert!(
                    host_allowed(m.hosts(), h).is_none(),
                    "{h} in the {} default",
                    m.name()
                );
                assert_eq!(revocation_host(REVOCATION_HOSTS, h).as_deref(), Some(*h));
                assert_eq!(
                    revocation_host(REVOCATION_HOSTS, &h.to_ascii_uppercase()).as_deref(),
                    Some(*h),
                    "case"
                );
                let http = Claim::Http(h.to_string());
                assert!(ok(*m, &http, 80, h), "{h}: {} plain HTTP on 80", m.name());
                for port in [443, 8080, 1119, 27015, 27050] {
                    assert!(!ok(*m, &http, port, h), "{h}: {} HTTP on {port}", m.name());
                }
                for claim in [
                    Claim::Tls(h.to_string()),
                    Claim::TlsNoName,
                    Claim::HttpNoHost,
                    Claim::Raw,
                    Claim::Incomplete,
                ] {
                    for port in [80, 443, 1119, 27015] {
                        assert!(
                            !ok(*m, &claim, port, h),
                            "{h}: {} {claim:?} on {port}",
                            m.name()
                        );
                    }
                }
                // an address looked up for a revocation host carries no vendor request
                assert!(
                    !ok(*m, &Claim::Http(valve.to_string()), 80, h),
                    "{h}: vendor Host"
                );
                assert!(
                    !ok(*m, &Claim::Tls(valve.to_string()), 443, h),
                    "{h}: vendor TLS"
                );
                // and a vendor's address carries no revocation request
                assert!(
                    !ok(*m, &http, 80, valve),
                    "{h}: revocation Host to a vendor address"
                );
                // R3: an address looked up for one revocation server takes requests for it only
                for other in REVOCATION_HOSTS.iter().filter(|o| *o != h) {
                    assert!(
                        !ok(*m, &Claim::Http(other.to_string()), 80, h),
                        "{other} at an address looked up for {h}"
                    );
                }
            }
            // exact names: no subdomain, parent domain or look-alike
            for h in [
                "x.ocsp.digicert.com",
                "digicert.com",
                "ocsp.digicert.com.example",
                "ocsp-digicert.com",
                "crl3.digicert.com.evil.net",
                "lencr.org",
                "c.lencr.org",
                "pki.goog",
                "ocsp.pki.goog",
                "amazontrust.com",
                "ocsp.r2m02.amazontrust.com",
                "cacerts.digicert.com",
                "i.pki.goog",
            ] {
                assert!(revocation_host(REVOCATION_HOSTS, h).is_none(), "{h}");
                assert!(!ok(*m, &Claim::Http(h.into()), 80, h), "{h}: {}", m.name());
            }
            // the mode's own hosts keep their rules
            assert!(ok(*m, &Claim::Http(valve.to_string()), 80, valve));
        }
        // the keep-alive guard on a revocation connection takes its own server's requests only,
        // by exact name (R2)
        let plan = Plan {
            host: "ocsp.digicert.com".into(),
            by: "ocsp.digicert.com".into(),
            revocation: true,
        };
        let guard = |input: &str| {
            let mut out = Vec::new();
            let (list, exact) = plan.guard(Mode::Steam);
            let (_, why, _) = guard_http(
                &list,
                exact,
                None,
                80,
                std::io::Cursor::new(input.as_bytes().to_vec()),
                &mut out,
                Vec::new(),
            );
            why
        };
        let ocsp = "POST / HTTP/1.1\r\nHost: ocsp.digicert.com\r\nContent-Type: application/ocsp-request\r\nContent-Length: 4\r\n\r\nabcd";
        let crl = "GET /DigiCertGlobalG2TLSRSASHA2562020CA1-1.crl HTTP/1.1\r\nHost: crl3.digicert.com\r\n\r\n";
        let vendor = "GET / HTTP/1.1\r\nHost: store.steampowered.com\r\n\r\n";
        let sub = "GET / HTTP/1.1\r\nHost: x.ocsp.digicert.com\r\n\r\n";
        let abs = "GET http://x.ocsp.digicert.com/ HTTP/1.1\r\nHost: x.ocsp.digicert.com\r\n\r\n";
        assert_eq!(guard(ocsp), None);
        assert_eq!(guard(&format!("{ocsp}{ocsp}")), None, "keep-alive");
        assert!(
            guard(&format!("{ocsp}{crl}")).is_some(),
            "keep-alive to another CA server"
        );
        for bad in [sub, abs] {
            assert!(guard(&format!("{ocsp}{bad}")).is_some(), "R2: {bad}");
            assert!(guard(bad).is_some(), "R2: {bad}");
        }
        assert!(
            guard(&format!("{ocsp}{vendor}"))
                .unwrap()
                .contains("not allowlisted")
        );
        assert!(guard(vendor).is_some());
    }

    /// An address a CA and a vendor share keeps both names, each with its own
    /// rules, whatever order the lookups came in; the relay holds a revocation connection to its
    /// own server by exact name and any other connection to the mode's list.
    #[test]
    fn a_shared_ca_and_vendor_address_keeps_both_names() {
        let ca = "ocsp.digicert.com";
        let vendor = "store.steampowered.com";
        let plan = |names: &[&str], claim: &Claim, port: u16| {
            let names: Vec<(String, bool)> = names.iter().map(|n| (n.to_string(), true)).collect();
            relay_plan(Mode::Steam, &[], REVOCATION_HOSTS, claim, port, &names)
        };
        for names in [[ca, vendor], [vendor, ca]] {
            let tls = plan(&names, &Claim::Tls(vendor.into()), 443).unwrap();
            assert_eq!(
                (tls.host.as_str(), tls.by.as_str(), tls.revocation),
                (vendor, vendor, false)
            );
            let (list, exact) = tls.guard(Mode::Steam);
            assert!(!exact && list == Mode::Steam.hosts(), "{names:?}");
            let get = plan(&names, &Claim::Http(vendor.into()), 80).unwrap();
            assert!(!get.revocation, "{names:?}");
            assert_eq!(get.guard(Mode::Steam).0, Mode::Steam.hosts());
            let rev = plan(&names, &Claim::Http(ca.into()), 80).unwrap();
            assert_eq!(
                (rev.host.as_str(), rev.by.as_str(), rev.revocation),
                (ca, ca, true)
            );
            assert_eq!(rev.guard(Mode::Steam), (vec![ca], true));
            for (claim, port) in [
                (Claim::Http("crl3.digicert.com".into()), 80),
                (Claim::Http(ca.into()), 443),
                (Claim::Tls(ca.into()), 443),
                (Claim::Raw, 80),
                (Claim::HttpNoHost, 80),
            ] {
                assert!(
                    plan(&names, &claim, port).is_err(),
                    "{names:?} {claim:?} {port}"
                );
            }
        }
        // one name: the CA's address takes no vendor request, the vendor's no CA request
        assert!(plan(&[ca], &Claim::Tls(vendor.into()), 443).is_err());
        assert!(plan(&[ca], &Claim::Http(vendor.into()), 80).is_err());
        assert!(plan(&[vendor], &Claim::Http(ca.into()), 80).is_err());
        // the most recent name's reason when every name refuses
        let why = plan(&[ca, vendor], &Claim::Raw, 80).unwrap_err();
        assert!(why.contains(ca), "{why}");
        // the switch off: no revocation server at all
        let off = relay_plan(
            Mode::Steam,
            &[],
            revocation_list(Mode::Steam, false),
            &Claim::Http(ca.into()),
            80,
            &[(ca.to_string(), true)],
        );
        assert!(off.is_err());
    }

    /// The relay's byte count survives a reset after data (io::copy's error dropped it).
    #[test]
    fn copy_counted_keeps_the_count_through_an_error() {
        struct ThenReset(Vec<Vec<u8>>);
        impl Read for ThenReset {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                match self.0.pop() {
                    Some(b) => {
                        out[..b.len()].copy_from_slice(&b);
                        Ok(b.len())
                    }
                    None => Err(io::Error::from(io::ErrorKind::ConnectionReset)),
                }
            }
        }
        let mut out = Vec::new();
        let mut from = ThenReset(vec![vec![3; 31], vec![2; 150], vec![1; 517]]);
        assert_eq!(copy_counted(&mut from, &mut out), 698);
        assert_eq!(out.len(), 698);
        let mut clean = std::io::Cursor::new(vec![7u8; 40_000]);
        assert_eq!(copy_counted(&mut clean, &mut Vec::new()), 40_000);
    }

    /// A refused line is marked `revocation` only when the claim names a revocation
    /// server or the address belongs to revocation servers alone.
    #[test]
    fn refused_lines_are_marked_revocation_only_for_ca_traffic() {
        let (ca, vendor) = ("ocsp.digicert.com", "store.steampowered.com");
        let mark = |claim: Option<&Claim>, names: &[&str]| {
            refused_revocation(Mode::Steam, REVOCATION_HOSTS, claim, names)
        };
        let tls_vendor = Claim::Tls(vendor.into());
        let http_ca = Claim::Http(ca.into());
        assert!(
            !mark(Some(&tls_vendor), &[ca, vendor]),
            "vendor claim at a shared address"
        );
        assert!(!mark(Some(&Claim::Raw), &[vendor, ca]));
        assert!(
            mark(Some(&http_ca), &[ca, vendor]),
            "CA claim at a shared address"
        );
        assert!(
            mark(Some(&tls_vendor), &[ca]),
            "anything at a CA-only address"
        );
        assert!(mark(None, &[ca]) && !mark(None, &[ca, vendor]) && !mark(None, &[]));
        assert!(!mark(Some(&tls_vendor), &[vendor]));
        assert!(
            !refused_revocation(Mode::Steam, &[], Some(&http_ca), &[ca]),
            "switch off"
        );
    }

    /// A lookup adds its name to the address's names (most recent last, one entry
    /// per name, at most NAMES_PER_ADDRESS) instead of replacing the last one.
    #[test]
    fn an_address_keeps_every_recent_name() {
        let dir = std::env::temp_dir().join(format!("vmm-egress-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ip = Ipv4Addr::new(192, 0, 2, 7);
        let proxy = Proxy {
            mode: Mode::Steam,
            test: Vec::new(),
            revocation: REVOCATION_HOSTS,
            names: Mutex::new(HashMap::new()),
            log: Mutex::new(File::create(dir.join("egress.jsonl")).unwrap()),
            pair: Mutex::new(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()),
            next_id: AtomicU64::new(1),
            blizzard_game: false,
            blizzard_game_conns: AtomicU64::new(0),
        };
        let add = |n: &str| proxy.remember(&[ip], n);
        let names = || -> Vec<String> {
            proxy.names.lock().unwrap()[&ip]
                .iter()
                .map(|(n, _)| n.clone())
                .collect()
        };
        add("store.steampowered.com");
        add("ocsp.digicert.com");
        add("store.steampowered.com");
        assert_eq!(names(), ["ocsp.digicert.com", "store.steampowered.com"]);
        for i in 0..10 {
            add(&format!("h{i}.steampowered.com"));
        }
        assert_eq!(names().len(), NAMES_PER_ADDRESS);
        assert_eq!(names().last().unwrap(), "h9.steampowered.com");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// VMMATE_REVOCATION_HOSTS=0 reaches the broker as --revocation-hosts 0 and
    /// leaves it no revocation server; a broker started in the other state is stopped.
    #[test]
    fn the_revocation_switch_reaches_the_broker() {
        let base = |extra: &[&str]| {
            let mut a: Vec<String> = [
                "--socket",
                "/tmp/s",
                "--log",
                "/tmp/l",
                "--env-dir",
                "/tmp/e",
                "--mode",
                "gog",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            a.extend(extra.iter().map(|s| s.to_string()));
            parse_opts(&a)
        };
        assert!(base(&[]).unwrap().revocation);
        assert!(!base(&["--revocation-hosts", "0"]).unwrap().revocation);
        assert!(
            base(&["--revocation-hosts", "1"]).is_none(),
            "only 0 is a value"
        );
        assert_eq!(revocation_list(Mode::Gog, true), REVOCATION_HOSTS);
        assert!(revocation_list(Mode::Gog, false).is_empty());
        let d = std::env::temp_dir().join(format!("vmm-broker-rev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // nothing runs: no broker to stop, whatever the state
        assert!(stop_stale_test_broker(&d, None, false, false));
        std::fs::write(d.join(REVOCATION_OFF_FILE), "0").unwrap();
        assert!(stop_stale_test_broker(&d, None, false, false), "same state");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn gamesci_hosts_only_for_wukong_bench_with_the_switch() {
        assert_eq!(
            GAMESCI_HOSTS.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            ["wukong-bench"]
        );
        let hosts = GAMESCI_HOSTS
            .iter()
            .flat_map(|(_, h)| h.iter())
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(hosts.len(), 5);
        let has = |mode: Mode, t: &str, switch: bool, h: &str| {
            test_hosts(mode, t, switch).is_some_and(|l| test_host(&l, h).is_some())
        };
        for h in &hosts {
            assert!(
                has(Mode::Steam, "wukong-bench", true, h),
                "{h}: the opted-in run"
            );
            assert!(
                !has(Mode::Steam, "wukong-bench", false, h),
                "{h}: off by default"
            );
            for t in [
                "stellarblade-demo",
                "tf2",
                "re4-demo",
                "WUKONG-BENCH",
                "wukong-bench-dx11",
                "",
            ] {
                assert!(!has(Mode::Steam, t, true, h), "{h}: another title ({t})");
            }
            for m in ALLOWLIST_MODES {
                assert!(
                    host_allowed(m.hosts(), h).is_none(),
                    "{h} in the {} default",
                    m.name()
                );
                if *m != Mode::Steam {
                    assert!(
                        !has(*m, "wukong-bench", true, h),
                        "{h}: {} environment",
                        m.name()
                    );
                }
            }
            assert!(
                DENUVO_HOSTS.iter().all(|(_, d)| !d.contains(h)),
                "{h} is not a Denuvo host"
            );
        }
    }

    #[test]
    fn denuvo_test_hosts_only_for_two_titles_with_the_switch() {
        for t in DENUVO_TEST_TITLES {
            let own = DENUVO_HOSTS.iter().find(|(n, _)| n == t).map(|(_, h)| {
                let g = GAMESCI_HOSTS.iter().filter(|(n, _)| n == t);
                h.iter()
                    .chain(g.flat_map(|(_, g)| g.iter()))
                    .copied()
                    .collect::<Vec<_>>()
            });
            assert!(own.is_some(), "{t} has a host entry");
            assert_eq!(test_hosts(Mode::Steam, t, true), own);
            assert_eq!(test_hosts(Mode::Steam, t, false), None, "off by default");
            assert_eq!(
                test_hosts(Mode::Epic, t, true),
                None,
                "Steam environments only"
            );
        }
        for t in [
            "re4-demo",
            "tf2",
            "cs2",
            "WUKONG-BENCH",
            "wukong-bench-dx11",
            "",
        ] {
            assert_eq!(
                test_hosts(Mode::Steam, t, true),
                None,
                "{t} stays Valve-only"
            );
        }
        assert_eq!(DENUVO_TEST_TITLES, ["wukong-bench", "stellarblade-demo"]);
        // the release default lists never take a Denuvo host
        assert_eq!(
            DENUVO_HOSTS.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            DENUVO_TEST_TITLES
        );
        for m in ALLOWLIST_MODES {
            for h in DENUVO_HOSTS.iter().flat_map(|(_, h)| h.iter()) {
                assert!(host_allowed(m.hosts(), h).is_none(), "{h} in {}", m.name());
            }
        }
        assert_eq!(
            STEAM_HOSTS.len(),
            15,
            "STEAM_HOSTS changed: review the release default"
        );
        // the proxy takes only a listed title
        let args = |t: &str| -> Vec<String> {
            [
                "--socket",
                "s",
                "--log",
                "l",
                "--env-dir",
                "d",
                "--mode",
                "steam",
                "--test-title",
                t,
            ]
            .iter()
            .map(|s| s.to_string())
            .collect()
        };
        assert!(parse_opts(&args("wukong-bench")).is_some());
        assert!(parse_opts(&args("tf2")).is_none());
        // ports: 80 and 443 only for the vendors, plus Battle.net's online service port
        assert!(Mode::Gog.port_allowed(443) && Mode::Gog.port_allowed(80));
        assert!(Mode::Battlenet.port_allowed(1119) && !Mode::Gog.port_allowed(1119));
        let bgs = "eu.actual.battle.net";
        assert!(mode_verdict(Mode::Battlenet, &Claim::Tls(bgs.into()), 1119).is_ok());
        assert!(mode_verdict(Mode::Battlenet, &Claim::Http(bgs.into()), 1119).is_err());
        assert!(mode_verdict(Mode::Battlenet, &Claim::TlsNoName, 1119).is_err());
        assert!(mode_verdict(Mode::Battlenet, &Claim::Http(bgs.into()), 80).is_ok());
        // TLS without a server name on 1119: the host the client's lookup resolved decides
        let bn = |claim: &Claim, port: u16, resolved: &str| {
            list_verdict(Mode::Battlenet, BATTLENET_HOSTS, claim, port, resolved)
        };
        assert_eq!(bn(&Claim::TlsNoName, 1119, bgs).as_deref(), Ok(bgs));
        assert!(bn(&Claim::TlsNoName, 1119, "evil.example").is_err());
        // only the online service's names, never another allowlisted (CDN, third-party) name
        for other in [
            "bnetaccount.akamaized.net",
            "js.datadome.co",
            "battle.net",
            "blizzard.com",
        ] {
            assert!(bn(&Claim::TlsNoName, 1119, other).is_err(), "{other}");
        }
        assert!(bn(&Claim::TlsNoName, 1119, "us.actual.battle.net").is_ok());
        assert!(bn(&Claim::TlsNoName, 1119, "battle.net.evil.example").is_err());
        assert!(bn(&Claim::TlsNoName, 1119, "").is_err());
        assert!(bn(&Claim::TlsNoName, 443, bgs).is_err(), "only on 1119");
        assert!(bn(&Claim::Http(bgs.into()), 1119, bgs).is_err());
        assert!(bn(&Claim::HttpNoHost, 1119, bgs).is_err());
        assert!(bn(&Claim::Raw, 1119, bgs).is_err());
        assert!(
            list_verdict(Mode::Gog, GOG_HOSTS, &Claim::TlsNoName, 1119, "gog.com").is_err(),
            "Battle.net mode only"
        );
        assert!(
            !Mode::Gog.port_allowed(27017)
                && !Mode::Epic.port_allowed(22)
                && !Mode::Ea.port_allowed(8080)
        );
        assert!(Mode::Steam.port_allowed(27017));
        // no vendor list overlaps another's or Valve's, except GOG's Sign in with Steam hosts,
        // which only GOG and Steam share, and recaptcha.net, which
        // only GOG and Rockstar share (decided 2026-11-05)
        let gog_steam = [
            "steamcommunity.com",
            "steampowered.com",
            "steamstatic.com",
            "steamcommunity-a.akamaihd.net",
            "steamstore-a.akamaihd.net",
        ];
        for h in gog_steam {
            assert!(host_allowed(GOG_HOSTS, h).is_some() && host_allowed(STEAM_HOSTS, h).is_some());
        }
        for a in ALLOWLIST_MODES {
            for b in ALLOWLIST_MODES {
                if a != b {
                    for h in a.hosts() {
                        let pair =
                            matches!((a, b), (Mode::Gog, Mode::Steam) | (Mode::Steam, Mode::Gog));
                        if pair && gog_steam.iter().any(|g| host_allowed(&[*g], h).is_some()) {
                            continue;
                        }
                        let captcha = matches!(
                            (a, b),
                            (Mode::Gog, Mode::Rockstar) | (Mode::Rockstar, Mode::Gog)
                        );
                        if captcha && host_allowed(&["recaptcha.net"], h).is_some() {
                            continue;
                        }
                        assert!(
                            host_allowed(b.hosts(), h).is_none(),
                            "{h} of {a:?} is open in {b:?}"
                        );
                    }
                }
            }
        }
    }

    /// Security review 1 (2026-10-28): the guest may unlink or replace the broker's socket
    /// (the server directory is its to write); the broker binds it again within a second and
    /// keeps serving, it holds the environment's lock (a second broker steps aside), and the
    /// controller sees it running.
    #[test]
    fn a_guest_taking_the_socket_does_not_stop_the_broker() {
        let dir = std::env::temp_dir().join(format!("vmm-broker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (server, logs) = (dir.join("server"), dir.join("egress"));
        for d in [&server, &logs] {
            std::fs::create_dir_all(d).unwrap();
        }
        let policy = logs.join("policy.json");
        std::fs::write(&policy, b"{}").unwrap();
        let opts = || Opts {
            socket: server.join(SOCKET_NAME),
            log: logs.join("egress.jsonl"),
            env_dir: dir.clone(),
            mode: Mode::Internet,
            policy: Some(policy.clone()),
            test_title: None,
            blizzard_game: false,
            revocation: true,
        };
        let sock = server.join(SOCKET_NAME);
        let o = opts();
        std::thread::spawn(move || serve_internet(&o));
        let up = |within: Duration| {
            let t = Instant::now();
            while t.elapsed() < within {
                if proxy_alive(&sock) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        };
        assert!(up(Duration::from_secs(5)), "the broker did not start");
        assert_eq!(broker_state(&logs), BrokerState::Running);
        // unlinked
        std::fs::remove_file(&sock).unwrap();
        assert!(!proxy_alive(&sock));
        assert!(
            up(Duration::from_secs(3)),
            "not bound again after an unlink"
        );
        // replaced by a file of the guest's
        std::fs::remove_file(&sock).unwrap();
        std::fs::write(&sock, b"guest").unwrap();
        assert!(
            up(Duration::from_secs(3)),
            "not bound again after a replacement"
        );
        // the answers are the broker's
        let mut s = UnixStream::connect(&sock).unwrap();
        s.write_all(b"R example.com\n").unwrap();
        let mut b = [0u8; 2];
        s.read_exact(&mut b).unwrap();
        assert!(&b == b"OK" || &b == b"NO", "{b:?}");
        // one broker per environment
        let second = serve_internet(&opts()).unwrap_err();
        assert_eq!(second.kind(), io::ErrorKind::AddrInUse);
        assert!(proxy_alive(&sock));
        let log = std::fs::read_to_string(logs.join("egress.jsonl")).unwrap();
        assert!(log.matches("\"rebind\"").count() >= 2, "{log}");
        // the environment goes: the watchdog stops the broker within its 15 s check
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// fix-r14: after an env_reset the prefix's wineserver directory, so the broker's socket,
    /// changes. The running broker records the socket it serves, stops cleanly when the
    /// controller asks (Stopped, not Died), and the broker for the new directory then starts
    /// and is not stopped by the earlier request.
    #[test]
    fn a_broker_stops_when_asked_and_the_next_one_serves_the_new_socket() {
        let dir = std::env::temp_dir().join(format!("vmm-broker-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (old_srv, new_srv, logs) = (
            dir.join("server-1"),
            dir.join("server-2"),
            dir.join("egress"),
        );
        for d in [&old_srv, &new_srv, &logs] {
            std::fs::create_dir_all(d).unwrap();
        }
        let policy = logs.join("policy.json");
        std::fs::write(&policy, b"{}").unwrap();
        let opts = |srv: &Path| Opts {
            socket: srv.join(SOCKET_NAME),
            log: logs.join("egress.jsonl"),
            env_dir: dir.clone(),
            mode: Mode::Internet,
            policy: Some(policy.clone()),
            test_title: None,
            blizzard_game: false,
            revocation: true,
        };
        let up = |sock: &Path| {
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(5) {
                if proxy_alive(sock) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        };
        let (old_sock, new_sock) = (old_srv.join(SOCKET_NAME), new_srv.join(SOCKET_NAME));
        let o = opts(&old_srv);
        let first = std::thread::spawn(move || serve_internet(&o));
        assert!(up(&old_sock), "the first broker did not start");
        assert_eq!(broker_state(&logs), BrokerState::Running);
        assert_eq!(broker_socket(&logs).as_deref(), Some(old_sock.as_path()));
        // the reset's request without a wait, then ensure_proxy's wait
        assert!(!stop_broker(&logs, Duration::ZERO));
        assert!(
            stop_broker(&logs, Duration::from_secs(5)),
            "the broker did not stop"
        );
        assert!(first.join().unwrap().is_ok());
        // Every connection was cut while the state still said running, so a broker
        // ending between the cut and the write reads as died, never as stopped
        let at_cut: Vec<_> = lk_at_cut()
            .iter()
            .filter(|(d, ..)| *d == logs)
            .cloned()
            .collect();
        assert_eq!(at_cut.len(), 1, "{at_cut:?}");
        assert_eq!(at_cut[0].1, "running");
        assert_eq!(at_cut[0].2, (0, 0));
        assert_eq!(broker_state(&logs), BrokerState::Stopped);
        assert!(!proxy_alive(&old_sock));
        let log = std::fs::read_to_string(logs.join("egress.jsonl")).unwrap();
        assert!(log.contains("the controller asked it to stop"), "{log}");
        // a request left behind, or one naming another broker's nonce (a controller that read
        // the record just before this broker replaced it), is not the next broker's
        let old_nonce = broker_record(&logs).unwrap().0.unwrap();
        std::fs::write(logs.join(STOP_NAME), &old_nonce).unwrap();
        let o = opts(&new_srv);
        std::thread::spawn(move || serve_internet(&o));
        assert!(up(&new_sock), "the second broker did not start");
        let new_nonce = broker_record(&logs).unwrap().0.unwrap();
        assert_ne!(new_nonce, old_nonce);
        std::fs::write(logs.join(STOP_NAME), &old_nonce).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        assert!(
            proxy_alive(&new_sock),
            "the second broker took another broker's request"
        );
        assert_eq!(broker_state(&logs), BrokerState::Running);
        assert_eq!(broker_socket(&logs).as_deref(), Some(new_sock.as_path()));
        assert!(stop_broker(&logs, Duration::from_secs(5)));
        // no broker: nothing to ask
        assert!(stop_broker(&logs, Duration::ZERO));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A proxy answering on the socket is reused only when it is this environment's own
    /// broker serving this socket; another one there is refused, never adopted with its mode,
    /// internet policy and test hosts.
    #[test]
    fn a_foreign_proxy_on_the_socket_is_never_reused() {
        let d = PathBuf::from(format!("/tmp/vmm-e2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (server, logs) = (d.join("srv"), d.join("logs"));
        std::fs::create_dir_all(&server).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        let socket = socket_path(&server);
        let _foreign = UnixListener::bind(&socket).unwrap();
        let log = logs.join("egress.log");
        let refused = |r: crate::error::Result<PathBuf>| {
            let e = r.unwrap_err().to_string();
            assert!(e.contains("not this environment's"), "{e}");
        };
        refused(ensure_proxy(&d, &d, &server, &log, Mode::Steam, None, None));
        // this environment's broker before it recorded a socket: not reused (W4)
        let lock = take_broker_lock(&logs).unwrap().unwrap();
        write_broker_state(&logs, "running");
        refused(ensure_proxy(&d, &d, &server, &log, Mode::Steam, None, None));
        // this environment's own broker serving this socket: reused
        broker_started(&logs, &socket).unwrap();
        assert_eq!(
            ensure_proxy(&d, &d, &server, &log, Mode::Steam, None, None).unwrap(),
            socket
        );
        // its record names another socket (the prefix was re-cloned): the one answering here is
        // not its
        broker_started(&logs, Path::new("/tmp/elsewhere/egress.sock")).unwrap();
        refused(ensure_proxy(&d, &d, &server, &log, Mode::Steam, None, None));
        drop(lock);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review 2026-10-28 (4): a broker whose record has no nonce (the first fix-r14 brokers:
    /// the socket path alone, and they stop on any request) is still stopped.
    #[test]
    fn a_broker_without_a_nonce_is_still_stopped() {
        let d = std::env::temp_dir().join(format!("vmm-broker-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let lock = take_broker_lock(&d).unwrap().unwrap();
        write_broker_state(&d, "running");
        std::fs::write(d.join(SOCKET_RECORD_NAME), b"/tmp/old/egress.sock").unwrap();
        assert_eq!(
            broker_record(&d),
            Some((None, PathBuf::from("/tmp/old/egress.sock")))
        );
        // the old broker's watchdog: any stop file stops it
        let d2 = d.clone();
        let old = std::thread::spawn(move || {
            while !d2.join(STOP_NAME).exists() {
                std::thread::sleep(Duration::from_millis(20));
            }
            write_broker_state(&d2, "stopped");
            drop(lock);
        });
        assert!(stop_broker(&d, Duration::from_secs(5)));
        old.join().unwrap();
        assert_eq!(broker_state(&d), BrokerState::Stopped);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A broker started with a test title is stopped by the next launch that passes
    /// another title or none (the switch went off), and kept when the title is the same.
    #[test]
    fn a_broker_with_a_stale_test_title_is_stopped() {
        let d = std::env::temp_dir().join(format!("vmm-broker-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let lock = take_broker_lock(&d).unwrap().unwrap();
        write_broker_state(&d, "running");
        let nonce = broker_started(&d, Path::new("/tmp/t/egress.sock")).unwrap();
        std::fs::write(d.join(TEST_TITLE_FILE), "wukong-bench").unwrap();
        let d2 = d.clone();
        let broker = std::thread::spawn(move || {
            while !stop_requested(&d2, &nonce) {
                std::thread::sleep(Duration::from_millis(20));
            }
            write_broker_state(&d2, "stopped");
            drop(lock);
        });
        assert!(stop_stale_test_broker(
            &d,
            Some("wukong-bench"),
            false,
            true
        ));
        assert_eq!(broker_state(&d), BrokerState::Running, "same title: kept");
        assert!(!d.join(STOP_NAME).exists());
        assert!(stop_stale_test_broker(&d, None, false, true));
        broker.join().unwrap();
        assert_eq!(
            broker_state(&d),
            BrokerState::Stopped,
            "switch off: stopped"
        );
        assert!(
            stop_stale_test_broker(&d, None, false, true),
            "nothing runs"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A Battle.net broker started with the Blizzard game-server switch in the other state is
    /// stopped by the next launch, so turning the switch off takes effect.
    #[test]
    fn a_broker_with_a_stale_blizzard_game_switch_is_stopped() {
        let d = std::env::temp_dir().join(format!("vmm-broker-bz-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let lock = take_broker_lock(&d).unwrap().unwrap();
        write_broker_state(&d, "running");
        let nonce = broker_started(&d, Path::new("/tmp/t/egress.sock")).unwrap();
        std::fs::write(d.join(BLIZZARD_GAME_FILE), "1").unwrap();
        let d2 = d.clone();
        let broker = std::thread::spawn(move || {
            while !stop_requested(&d2, &nonce) {
                std::thread::sleep(Duration::from_millis(20));
            }
            write_broker_state(&d2, "stopped");
            drop(lock);
        });
        assert!(stop_stale_test_broker(&d, None, true, true));
        assert_eq!(broker_state(&d), BrokerState::Running, "same switch: kept");
        assert!(stop_stale_test_broker(&d, None, false, true));
        broker.join().unwrap();
        assert_eq!(
            broker_state(&d),
            BrokerState::Stopped,
            "switch off: stopped"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A broker started with the revocation switch in the other state is stopped by
    /// the next launch (either way), one in the same state is kept.
    #[test]
    fn a_broker_with_a_stale_revocation_switch_is_stopped() {
        for started_off in [true, false] {
            let d = std::env::temp_dir().join(format!(
                "vmm-broker-rev-{}-{started_off}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            let lock = take_broker_lock(&d).unwrap().unwrap();
            write_broker_state(&d, "running");
            let nonce = broker_started(&d, Path::new("/tmp/t/egress.sock")).unwrap();
            if started_off {
                std::fs::write(d.join(REVOCATION_OFF_FILE), "0").unwrap();
            }
            let d2 = d.clone();
            let broker = std::thread::spawn(move || {
                while !stop_requested(&d2, &nonce) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                write_broker_state(&d2, "stopped");
                drop(lock);
            });
            let same = !started_off;
            assert!(stop_stale_test_broker(&d, None, false, same));
            assert_eq!(
                broker_state(&d),
                BrokerState::Running,
                "same switch: kept ({started_off})"
            );
            assert!(stop_stale_test_broker(&d, None, false, !same));
            broker.join().unwrap();
            assert_eq!(
                broker_state(&d),
                BrokerState::Stopped,
                "switch flipped: stopped ({started_off})"
            );
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    /// A non-ASCII request line, and an absolute-form target whose port is
    /// not the connection's, are refused.
    #[test]
    fn http_guard_refuses_non_ascii_lines_and_other_target_ports() {
        for bad in [
            "GET /\u{a0}http://evil.example/ HTTP/1.1\r\nHost: epicgames.com\r\n\r\n",
            "GET http://epicgames.com:8080/ HTTP/1.1\r\nHost: epicgames.com\r\n\r\n",
            "GET http://epicgames.com:/ HTTP/1.1\r\nHost: epicgames.com\r\n\r\n",
            "GET http://epicgames.com:443/ HTTP/1.1\r\nHost: epicgames.com\r\n\r\n",
        ] {
            let (out, why) = guarded(bad);
            assert_eq!(out, "", "{bad:?}");
            assert!(why.is_some(), "{bad:?}");
        }
        for ok in [
            "GET http://epicgames.com:80/a HTTP/1.1\r\nHost: epicgames.com\r\n\r\n",
            "GET http://epicgames.com/a HTTP/1.1\r\nHost: epicgames.com:80\r\n\r\n",
            "GET /a HTTP/1.1\r\nHost: epicgames.com\r\nX: caf\u{e9}\r\n\r\n",
        ] {
            assert_eq!(guarded(ok), (ok.to_string(), None), "{ok:?}");
        }
    }

    /// The broker's state as the controller reads it from the lock and the state file.
    #[test]
    fn broker_states() {
        let d = std::env::temp_dir().join(format!("vmm-broker-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(broker_state(&d), BrokerState::Never);
        let lock = take_broker_lock(&d).unwrap().unwrap();
        write_broker_state(&d, "running");
        assert_eq!(broker_state(&d), BrokerState::Running);
        // a second taker waits, then steps aside
        let t = Instant::now();
        assert!(take_broker_lock(&d).unwrap().is_none());
        assert!(t.elapsed() >= Duration::from_secs(1));
        drop(lock);
        assert_eq!(broker_state(&d), BrokerState::Died);
        // two controllers checking at once both see it (the check shares the lock)
        let other = open_lock(&d).unwrap();
        flock_nb(&other, libc::LOCK_SH).unwrap();
        assert_eq!(broker_state(&d), BrokerState::Died);
        crate::lockfile::release(other);
        broker_died_handled(&d);
        assert_eq!(broker_state(&d), BrokerState::Stopped);
        // a link in place of the lock is not followed
        std::fs::remove_file(d.join(LOCK_NAME)).unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere"), d.join(LOCK_NAME)).unwrap();
        assert!(take_broker_lock(&d).is_err());
        assert!(!d.join("elsewhere").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Security review 1: running out of descriptors (or a connection gone before accept) is
    /// waited out, never the end of the accept loop.
    #[test]
    fn accept_errors_that_are_waited_out() {
        for e in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::ECONNABORTED,
            libc::EINTR,
            libc::EAGAIN,
        ] {
            assert!(
                accept_error_is_transient(&io::Error::from_raw_os_error(e)),
                "{e}"
            );
        }
        assert!(!accept_error_is_transient(&io::Error::from_raw_os_error(
            libc::EBADF
        )));
        assert!(!accept_error_is_transient(&io::Error::from_raw_os_error(
            libc::EINVAL
        )));
    }

    /// The proxy end to end on the host, without the network: an unresolved address and a
    /// disallowed name are refused, and both are logged.
    #[test]
    fn proxy_refuses_unresolved_addresses_and_names() {
        let dir = std::env::temp_dir().join(format!("vmm-egress-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let o = Opts {
            socket: dir.join(SOCKET_NAME),
            log: dir.join("egress.jsonl"),
            env_dir: dir.clone(),
            mode: Mode::Steam,
            policy: None,
            test_title: None,
            blizzard_game: false,
            revocation: true,
        };
        let sock = o.socket.clone();
        std::thread::spawn(move || serve(&o));
        let t = Instant::now();
        while !proxy_alive(&sock) && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let ask = |req: &str| {
            let mut s = UnixStream::connect(&sock).unwrap();
            s.write_all(req.as_bytes()).unwrap();
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out
        };
        assert_eq!(ask("R example.com\n"), "NO\n");
        assert_eq!(ask("R www.google.com\n"), "NO\n");
        assert_eq!(ask("C 1.1.1.1 443\n"), "NO\n");
        assert_eq!(ask("C 8.8.8.8 53\n"), "NO\n");
        assert_eq!(ask("C nonsense\n"), "NO\n");
        let log = std::fs::read_to_string(dir.join("egress.jsonl")).unwrap();
        assert!(
            log.contains("\"dns_refused\"") && log.contains("example.com"),
            "{log}"
        );
        assert_eq!(log.matches("\"refused\"").count(), 2, "{log}");
        // a socket the guest took away is bound again (re-review 2026-10-28), and a second
        // proxy steps aside
        std::fs::remove_file(&sock).unwrap();
        let t = Instant::now();
        while !proxy_alive(&sock) && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ask("C 1.1.1.1 443\n"), "NO\n");
        let again = Opts {
            socket: dir.join(SOCKET_NAME),
            log: dir.join("egress.jsonl"),
            env_dir: dir.clone(),
            mode: Mode::Steam,
            policy: None,
            test_title: None,
            blizzard_game: false,
            revocation: true,
        };
        assert_eq!(serve(&again).unwrap_err().kind(), io::ErrorKind::AddrInUse);
        assert_eq!(broker_state(&dir), BrokerState::Running);
        let log = std::fs::read_to_string(dir.join("egress.jsonl")).unwrap();
        assert!(log.contains("\"rebind\""), "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Through the proxy, nameless TLS on 1119 passes only to an address recently
    /// resolved for Battle.net's online service; other names, stale lookups and raw 0x16 bytes
    /// are refused (a passed one ends as connect_failed or connection: nothing listens on
    /// 127.0.0.1:1119 in the test).
    #[test]
    fn proxy_takes_nameless_tls_on_1119_only_for_the_online_service() {
        let dir = std::env::temp_dir().join(format!("vmm-egress-1119-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("egress.jsonl");
        let mut cases: Vec<(&str, Instant, Vec<u8>, bool)> = vec![
            (
                "us.actual.battle.net",
                Instant::now(),
                client_hello(None),
                true,
            ),
            (
                "bnetaccount.akamaized.net",
                Instant::now(),
                client_hello(None),
                false,
            ),
            (
                "us.actual.battle.net",
                Instant::now(),
                vec![0x16, 0, 0, 0, 0, 1, 2, 3],
                false,
            ),
        ];
        // a stale lookup (skipped when the host's monotonic clock is younger than the cap)
        if let Some(old) =
            Instant::now().checked_sub(SERVICE_NAME_MAX_AGE + Duration::from_secs(60))
        {
            cases.push(("us.actual.battle.net", old, client_hello(None), false));
        }
        for (i, (name, at, bytes, pass)) in cases.into_iter().enumerate() {
            let _ = std::fs::remove_file(&log);
            let proxy = Arc::new(Proxy {
                mode: Mode::Battlenet,
                test: Vec::new(),
                revocation: REVOCATION_HOSTS,
                names: Mutex::new(HashMap::from([(
                    Ipv4Addr::LOCALHOST,
                    vec![(name.to_string(), at)],
                )])),
                log: Mutex::new(File::create(&log).unwrap()),
                pair: Mutex::new(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()),
                next_id: AtomicU64::new(1),
                blizzard_game: false,
                blizzard_game_conns: AtomicU64::new(0),
            });
            let (a, b) = UnixStream::pair().unwrap();
            let p = proxy.clone();
            std::thread::spawn(move || p.handle(b));
            (&a).write_all(b"C 127.0.0.1 1119\n").unwrap();
            let r = net::recv_line(&a, Instant::now() + Duration::from_secs(10)).unwrap();
            assert_eq!(r.line, b"OK\n", "case {i}");
            drop(a);
            let mut s = TcpStream::from(r.fd.expect("a socket"));
            s.write_all(&bytes).unwrap();
            let t = Instant::now();
            let mut text = String::new();
            while t.elapsed() < Duration::from_secs(15) {
                text = std::fs::read_to_string(&log).unwrap_or_default();
                if ["\"refused\"", "\"connect_failed\"", "\"connection\""]
                    .iter()
                    .any(|e| text.contains(e))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(s);
            assert_eq!(
                !text.contains("\"refused\""),
                pass,
                "case {i} ({name}): {text}"
            );
            if pass {
                // the verdict passed and the relay dialled out (nothing listens on 1119 here)
                assert!(
                    text.contains("\"connect_failed\"") || text.contains("\"connection\""),
                    "case {i}: {text}"
                );
            } else {
                assert!(text.contains("\"claim\""), "case {i}: {text}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Option 1 (Hearthstone's game server by address): Blizzard's pinned prefixes on 1119 and
    /// 3724 only, Battle.net only, and off unless the switch is exactly `1`.
    #[test]
    fn blizzard_game_servers_by_prefix_and_port_only() {
        let hs = Ipv4Addr::new(5, 42, 177, 183);
        assert!(blizzard_game_allowed(hs, 1119) && blizzard_game_allowed(hs, 3724));
        for p in [0, 22, 80, 443, 1118, 1120, 3723, 3725, 27017] {
            assert!(!blizzard_game_allowed(hs, p), "port {p}");
        }
        for ip in [
            [8, 8, 8, 8],
            [35, 201, 91, 89],
            [5, 42, 159, 255],
            [5, 42, 180, 0],
            [127, 0, 0, 1],
            [10, 0, 0, 1],
            [192, 168, 1, 1],
            [0, 0, 0, 0],
            [255, 255, 255, 255],
        ] {
            assert!(!blizzard_game_allowed(Ipv4Addr::from(ip), 1119), "{ip:?}");
        }
        assert!(blizzard_game_allowed(Ipv4Addr::new(5, 42, 160, 0), 1119));
        assert!(blizzard_game_allowed(Ipv4Addr::new(5, 42, 179, 255), 3724));
        assert_eq!(
            BLIZZARD_GAME_V4.len(),
            56,
            "prefix list changed: refresh from AS57976"
        );
        for &(net, len) in BLIZZARD_GAME_V4 {
            let a = Ipv4Addr::from(net);
            assert!((16..=24).contains(&len), "{a}/{len}");
            assert_eq!(
                u32::from(a) & !(u32::MAX << (32 - u32::from(len))),
                0,
                "{a}/{len}"
            );
            assert!(
                !a.is_private() && !a.is_loopback() && !a.is_link_local() && !a.is_unspecified()
            );
        }
        // the switch: off unless exactly 1
        assert!(!switch_on(None) && !switch_on(Some("")) && !switch_on(Some("0")));
        assert!(!switch_on(Some("true")) && !switch_on(Some(" 1")) && switch_on(Some("1")));
        // the proxy's flag: Battle.net only, value 1 only
        let args = |mode: &str, v: Option<&str>| -> Vec<String> {
            let mut a: Vec<String> = [
                "--socket",
                "s",
                "--log",
                "l",
                "--env-dir",
                "d",
                "--mode",
                mode,
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            if let Some(v) = v {
                a.extend(["--blizzard-game".to_string(), v.to_string()]);
            }
            a
        };
        assert!(parse_opts(&args("battlenet", Some("1"))).is_some_and(|o| o.blizzard_game));
        assert!(parse_opts(&args("battlenet", None)).is_some_and(|o| !o.blizzard_game));
        assert!(parse_opts(&args("battlenet", Some("0"))).is_none());
        for m in ["steam", "gog", "epic", "ea", "rockstar", "ubisoft"] {
            assert!(parse_opts(&args(m, Some("1"))).is_none(), "{m}");
        }
    }

    /// The proxy refuses a nameless Blizzard game-server connect while the switch is off, and
    /// with it on still refuses other addresses and ports (no network: every case is a NO).
    #[test]
    fn blizzard_game_refusals_reach_no_network() {
        let dir = std::env::temp_dir().join(format!("vmm-egress-bz-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let proxy = |on: bool| {
            Arc::new(Proxy {
                mode: Mode::Battlenet,
                test: Vec::new(),
                revocation: REVOCATION_HOSTS,
                names: Mutex::new(HashMap::new()),
                log: Mutex::new(File::create(dir.join(format!("egress-{on}.jsonl"))).unwrap()),
                pair: Mutex::new(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()),
                next_id: AtomicU64::new(1),
                blizzard_game: on,
                blizzard_game_conns: AtomicU64::new(0),
            })
        };
        let ask = |p: &Arc<Proxy>, req: &str| {
            let (a, b) = UnixStream::pair().unwrap();
            let p = p.clone();
            let t = std::thread::spawn(move || p.handle(b));
            (&a).write_all(format!("C {req}\n").as_bytes()).unwrap();
            let r = net::recv_line(&a, Instant::now() + Duration::from_secs(5)).unwrap();
            t.join().unwrap();
            r.line
        };
        let off = proxy(false);
        assert_eq!(ask(&off, "5.42.177.183 1119"), b"NO\n", "switch off");
        let on = proxy(true);
        for req in [
            "5.42.177.183 443",
            "5.42.177.183 80",
            "8.8.8.8 1119",
            "35.201.91.89 3724",
        ] {
            assert_eq!(ask(&on, req), b"NO\n", "{req}");
        }
        assert_eq!(on.blizzard_game_conns.load(Ordering::Relaxed), 0);
        let log = std::fs::read_to_string(dir.join("egress-true.jsonl")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(log.matches("\"refused\"").count(), 4, "{log}");
    }

    /// The handover of the guest's end of the loopback pair (release-v1d, the TLS probe's
    /// first-attempt exit 7): requesters that take their reply late, many at once, each send
    /// bytes on the socket they received, and every one of them must reach the upstream. With
    /// the proxy's copy closed right after sendmsg (before the requester had received it),
    /// XNU's in-flight descriptor collection reset some of them: 0 bytes, "no request".
    #[test]
    fn handed_over_sockets_survive_a_slow_requester() {
        let dir = std::env::temp_dir().join(format!("vmm-egress-ho-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let up = (27015..=27050)
            .find_map(|p| TcpListener::bind((Ipv4Addr::LOCALHOST, p)).ok())
            .expect("a free Steam CM port on loopback");
        let port = up.local_addr().unwrap().port();
        let proxy = Arc::new(Proxy {
            mode: Mode::Steam,
            test: Vec::new(),
            revocation: REVOCATION_HOSTS,
            names: Mutex::new(HashMap::from([(
                Ipv4Addr::LOCALHOST,
                vec![("steampowered.com".to_string(), Instant::now())],
            )])),
            log: Mutex::new(File::create(dir.join("egress.jsonl")).unwrap()),
            pair: Mutex::new(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()),
            next_id: AtomicU64::new(1),
            blizzard_game: false,
            blizzard_game_conns: AtomicU64::new(0),
        });
        const N: usize = 48;
        let got = Arc::new(AtomicU64::new(0));
        let g2 = got.clone();
        let upstream = std::thread::spawn(move || {
            let _ = up.set_nonblocking(false);
            for _ in 0..N {
                let Ok((mut s, _)) = up.accept() else { return };
                let g = g2.clone();
                std::thread::spawn(move || {
                    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                    let mut b = [0u8; 5];
                    if s.read_exact(&mut b).is_ok() && &b == b"hello" {
                        g.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        let mut ts = vec![];
        for i in 0..N {
            let p = proxy.clone();
            ts.push(std::thread::spawn(move || {
                let (a, b) = UnixStream::pair().unwrap();
                std::thread::spawn(move || p.handle(b));
                (&a).write_all(format!("C 127.0.0.1 {port}\n").as_bytes())
                    .unwrap();
                // the requester (wineserver) takes its reply late
                std::thread::sleep(Duration::from_millis(20 + (i as u64 % 5) * 10));
                let r = net::recv_line(&a, Instant::now() + Duration::from_secs(10)).unwrap();
                assert_eq!(r.line, b"OK\n");
                drop(a);
                let mut s = TcpStream::from(r.fd.expect("a socket"));
                let ok = s.write_all(b"hello").is_ok();
                std::thread::sleep(Duration::from_millis(300));
                drop(s);
                ok
            }));
        }
        let wrote = ts
            .into_iter()
            .filter(|_| true)
            .map(|t| t.join().unwrap())
            .filter(|&w| w)
            .count();
        let t = Instant::now();
        while (got.load(Ordering::Relaxed) as usize) < N && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let n = got.load(Ordering::Relaxed) as usize;
        let log = std::fs::read_to_string(dir.join("egress.jsonl")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        drop(upstream);
        assert_eq!(
            (wrote, n),
            (N, N),
            "reached upstream; refused: {}",
            log.matches("no request").count()
        );
    }
}
