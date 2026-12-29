//! vmmate-svchost: one small Rust process in place of Wine's services.exe, rpcss.exe,
//! plugplay.exe, the EventLog svchost (docs/designs/rust-services.md, phase 2) and the
//! winedevice.exe driver host (phase 3: mountmgr, nsiproxy, NDIS, raw-input devices).
//!
//! Installed per environment as `C:\windows\system32\services.exe` (configuration, no
//! engine patch): wineboot starts it on every fresh wineserver and waits for its
//! "started" event. It serves, over Wine's RPC wire protocol (DCE/RPC on named pipes),
//! the service control manager (`\pipe\svcctl`), COM's local-server registry and thread ids
//! (`irpcss`), the running object table (`irot`), the endpoint mapper (`epmapper`) and
//! device-event fan-out (`\pipe\wine_plugplay`), and starts the services the environment
//! needs. As a driver host it speaks wineserver's device-manager protocol itself (devwin,
//! devproto, devices): the mount manager and volumes (mountmgr), the network store
//! interface with the sandbox's loopback-only view (nsi) and the virtual raw-input mouse
//! and keyboard (hid); Wine's own drivers start only on an engine whose protocol differs.
//!
//! The same binary is the environment's `wineboot.exe` (`boot`, `bootwin`): the per-boot
//! step Wine's wineboot did, without user32/shell32 in the boot process.
//!
//! Protocol and rules are platform-independent modules tested on the build machine; only
//! `win` touches the OS.

#![allow(
    clippy::result_unit_err,
    reason = "the library serves the executable, its tests and the fuzz targets; Conn::on_pdu's Err(()) only means: close the connection"
)]
#![cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "the host build compiles the platform-independent modules for tests only"
    )
)]

pub mod boot;
#[cfg(windows)]
pub mod bootwin;
pub mod config;
pub mod devices;
pub mod devproto;
#[cfg(windows)]
pub mod devwin;
pub mod hid;
pub mod icmp;
pub mod log;
pub mod mountmgr;
pub mod ndr;
pub mod nsi;
pub mod pdu;
pub mod plugplay;
pub mod rpcss;
pub mod scm;
pub mod serialports;
pub mod svcctl;
#[cfg(windows)]
pub mod win;

/// (process id, thread id) for log lines.
pub fn sys_ids() -> (u32, u32) {
    #[cfg(windows)]
    {
        win::ids()
    }
    #[cfg(not(windows))]
    {
        (std::process::id(), 0)
    }
}
