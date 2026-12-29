// SPDX-License-Identifier: LGPL-2.1-or-later
//! vmmate's dnsapi unix side (docs/designs/dnsapi-rust.md): the four unix calls
//! Wine 11.18's dnsapi.dll makes (dlls/dnsapi/dnsapi.h: get_searchlist, get_serverlist,
//! set_serverlist, query), served without the C resolver. Wine's libresolv.c keeps every answer in
//! the process's `_res`, which macOS shares across threads for programs built for an old minimum OS,
//! so Chromium's concurrent lookups double-free it. Here every call has its own state:
//!
//! - [`wire`]: the bounded DNS message encoder and response checks;
//! - [`conf`]: /etc/resolv.conf (servers, search list, timeout and attempts), parsed by us and
//!   re-read when the file changes;
//! - [`client`]: UDP with a TCP retry on truncation, glibc's retransmit schedule, `res_query`'s
//!   status rules, a fresh socket per attempt;
//! - [`unix`]: the unix-call tables (64-bit and WoW64), the vmmate netns view (engine patch 0140)
//!   and the forwarders to Wine's own library (dnsapi_wine.so), which serves every call only
//!   under the kill switch VMMATE_DNSAPI=0.

pub mod client;
pub mod conf;
pub mod stats;
pub mod unix;
pub mod wire;
