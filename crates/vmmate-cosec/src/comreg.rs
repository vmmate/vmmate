//! The registration wait of an out-of-process COM activation (OPT-LAUNCH, ledger R24;
//! docs/designs/opt-launch-com-regevent.md), asked by combase's glue (engine patch 0276) in place of
//! Wine's poll of RpcSs.
//!
//! An activator that starts a local server asked RpcSs for the class object every second for 30 s
//! (Wine; vmmate's patch 0208: every 10 ms). On Windows the client's activation call blocks in RPCSS
//! until the server registers the class. Here the activator creates a manual-reset event named after
//! the class once RpcSs did not have it, before it starts the server; the registering server sets it
//! right after RpcSs took the registration ([`registered`]). The activator resets the event before each
//! ask, asks, and waits on the server process and the event. A timed ask every [`REGISTERED_POLL_MS`]
//! stays as the safety net (a wake is missed only when two activators of one class race their
//! resets). The 30 s bound is counted in ticks since the start, and event wakes do not count
//! against [`MAXTRIES`]: a process that keeps setting the event costs asks, but cannot end the wait
//! early. A server process that exits within its first second ends the wait (E_NOINTERFACE), and
//! without an event (none could be made) the loop is 0208's.

use crate::{E_NOINTERFACE, Hresult, S_OK};

/// 0208's poll: an ask every 10 ms.
pub const POLL_MS: u32 = 10;
/// 0208's bound on the asks: 30 s of 10 ms polls.
pub const MAXTRIES: u32 = 30 * 1000 / POLL_MS;
/// The safety net's ask while the registration event is waited on.
pub const REGISTERED_POLL_MS: u32 = 100;
/// The whole wait, from the server's start.
pub const BOUND_MS: u32 = 30 * 1000;
/// A server process that exits this soon after its start ends the wait; later its handle is dropped.
pub const SERVER_EXIT_MS: u32 = 1000;

/// The event's name: in the global namespace, so a service in session 0 and a client in session 1
/// meet (each session's BaseNamedObjects links "Global" to \\BaseNamedObjects).
pub const EVENT_PREFIX: &str = "Global\\vmmate-com-registered-";
/// UTF-16 units of a name: the prefix, the braced GUID (38) and the NUL.
pub const NAME_UNITS: usize = EVENT_PREFIX.len() + 38 + 1;

/// The event's NUL-terminated name for the class `clsid` (a GUID's 16 bytes as they lie in memory):
/// the prefix and the GUID as StringFromGUID2 writes it, upper case, braced.
#[must_use]
pub fn event_name(clsid: &[u8; 16]) -> [u16; NAME_UNITS] {
    let c = clsid;
    let text = format!(
        "{EVENT_PREFIX}{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        u32::from_le_bytes([c[0], c[1], c[2], c[3]]),
        u16::from_le_bytes([c[4], c[5]]),
        u16::from_le_bytes([c[6], c[7]]),
        c[8],
        c[9],
        c[10],
        c[11],
        c[12],
        c[13],
        c[14],
        c[15],
    );
    let mut out = [0u16; NAME_UNITS];
    for (o, u) in out.iter_mut().zip(text.encode_utf16()) {
        *o = u;
    }
    out
}

/// What the wait needs from its process: combase's ask and server start, the event, the wait and
/// the tick count. `H` is a handle.
pub trait Host {
    type H: Copy;
    /// Asks RpcSs for the class object; true when it was there (the glue keeps the object).
    fn ask(&mut self) -> bool;
    /// Starts the server (combase: a service, a LocalServer32, a surrogate): Ok with the process
    /// handle to watch (None: no process, e.g. a service), or the failure the activation returns.
    fn start(&mut self) -> Result<Option<Self::H>, Hresult>;
    /// The class's registration event, created (None: it could not be).
    fn create_event(&mut self) -> Option<Self::H>;
    fn reset(&mut self, event: Self::H);
    /// Waits up to `ms` for one of `handles` (pumping COM messages, CoWaitForMultipleHandles):
    /// Some(index) of the signalled one, None on a timeout or when there is nothing to wait on.
    fn wait(&mut self, ms: u32, handles: &[Self::H]) -> Option<usize>;
    fn close(&mut self, h: Self::H);
    /// The tick count in ms (wraps).
    fn now(&mut self) -> u32;
}

/// The activation's wait: S_OK once RpcSs gave the class object, E_NOINTERFACE when the server
/// exited in its first second or the bound passed, or the server start's failure.
pub fn activate<T: Host>(host: &mut T) -> Hresult {
    let mut event: Option<T::H> = None;
    let mut server: Option<T::H> = None;
    let mut wait_ms = POLL_MS;
    let mut launch = 0u32;
    let mut tries = 0u32;
    let mut wakes = 0u32;
    let hr = loop {
        tries += 1;
        if tries - wakes > MAXTRIES {
            break E_NOINTERFACE;
        }
        if let Some(e) = event {
            host.reset(e);
        }
        if host.ask() {
            break S_OK;
        }
        if tries == 1 {
            event = host.create_event();
            if event.is_some() {
                wait_ms = REGISTERED_POLL_MS;
            }
            match host.start() {
                Ok(s) => server = s,
                Err(hr) => break hr,
            }
            launch = host.now();
        } else if event.is_some() && host.now().wrapping_sub(launch) >= BOUND_MS {
            break E_NOINTERFACE;
        }
        // with nothing to wait on (no event, no process) the wait returns at once and this spins to
        // the next ask, as 0208's loop does
        let handles: Vec<T::H> = [server, event].into_iter().flatten().collect();
        let start = host.now();
        let mut exited = false;
        loop {
            if let Some(i) = host.wait(wait_ms, &handles) {
                if server.is_some() && i == 0 {
                    exited = true;
                } else {
                    wakes += 1;
                }
                break;
            }
            if host.now().wrapping_sub(start) >= wait_ms {
                break;
            }
        }
        if exited {
            break E_NOINTERFACE;
        }
        if let Some(s) = server
            && host.now().wrapping_sub(launch) >= SERVER_EXIT_MS
        {
            host.close(s);
            server = None;
        }
    };
    for h in [server, event].into_iter().flatten() {
        host.close(h);
    }
    hr
}

#[cfg(test)]
mod tests;
