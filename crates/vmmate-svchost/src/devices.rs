//! The driver host: which device a request is for, the files clients hold open on them,
//! and the IRPs kept pending (the network change notifications nsi.dll asks for). The
//! wineserver side (devwin.rs) turns each request into a [`Call`] and executes the
//! returned [`Action`]; everything here is plain data, tested on the build machine.
//!
//! ICMP echo requests (icmp.rs) are kept pending too and completed by the request
//! thread when due ([`DevHost::due_echoes`]): at once for loopback, after the caller's
//! timeout for addresses nothing in the sandbox answers.
//!
//! Devices served (docs/designs/rust-services.md, phase 3):
//! - `\Device\MountPointManager` and the disk/volume devices (mountmgr.rs);
//! - `\Device\Nsi` (nsi.rs);
//! - the two virtual raw-input devices (mouse, keyboard) win32u's raw-input device list
//!   opens, when Wine's HID stack (winebus/winehid) is not running (hid.rs).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::devproto::{
    Call, IoctlBuf, Outcome, STATUS_INSUFFICIENT_RESOURCES, STATUS_INVALID_DEVICE_REQUEST,
    STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER, STATUS_SUCCESS,
};
use crate::icmp::Echo;
use crate::mountmgr::{MountMgr, SizeInfo};
use crate::nsi::{IOCTL_NSIPROXY_WINE_CHANGE_NOTIFICATION, IOCTL_NSIPROXY_WINE_ICMP_ECHO, Nsi};

/// Pending IRPs (change notifications) the host keeps at most; beyond that a request
/// fails instead of growing without bound.
pub const MAX_PENDING: usize = 1024;
/// Of those, ICMP echoes at most (Wine's nsiproxy keeps 256 echo handles), so long-timeout
/// pings cannot starve change notifications.
pub const MAX_ECHOES: usize = 256;
/// Open files tracked at most (a client that leaks handles hits this, not the host).
pub const MAX_FILES: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    MountMgr,
    /// Index into `MountMgr::disks`.
    Disk(usize),
    Nsi,
    /// A virtual raw-input device: the raw-input handle it reports (1 mouse, 2 keyboard).
    RawInput(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub kind: Kind,
    /// `\Device\...` name.
    pub name: Vec<u16>,
}

/// What the wineserver side must do for a request.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Report this result.
    Reply(Outcome),
    /// A CREATE: associate `ptr` with the new file object (set_kernel_object_ptr), then
    /// report success.
    Open { ptr: u64 },
    /// Keep the IRP; report it as pending with `token` as its pointer (a later cancel
    /// names it).
    Pend { token: u64 },
    /// Complete these held IRPs (by their server handles) with STATUS_CANCELLED, then
    /// report success for this request.
    Complete { handles: Vec<u32> },
}

pub struct DevHost {
    pub devices: Vec<Device>,
    pub mount: MountMgr,
    pub nsi: Nsi,
    /// File pointer -> device index.
    files: BTreeMap<u64, usize>,
    next_file: u64,
    /// IRP token -> (server handle of the IRP, file pointer).
    pending: BTreeMap<u64, (u32, u64)>,
    /// Pending ICMP echoes (also in `pending`): token -> (when it completes, its result).
    echoes: BTreeMap<u64, (Instant, Outcome)>,
    next_token: u64,
}

/// Device pointers are small tagged numbers, files and IRPs come from separate ranges:
/// wineserver only needs them unique per manager.
const DEVICE_PTR_BASE: u64 = 0x6d76_0000_0000;
const FILE_PTR_BASE: u64 = 0x6d76_1000_0000;
const IRP_PTR_BASE: u64 = 0x6d76_2000_0000;

impl DevHost {
    pub fn new(mount: MountMgr, nsi: Nsi, raw_input: bool) -> DevHost {
        let mut devices = vec![
            Device {
                kind: Kind::MountMgr,
                name: crate::ndr::w("\\Device\\MountPointManager"),
            },
            Device {
                kind: Kind::Nsi,
                name: crate::ndr::w("\\Device\\Nsi"),
            },
        ];
        for (i, d) in mount.disks.iter().enumerate() {
            devices.push(Device {
                kind: Kind::Disk(i),
                name: d.name.clone(),
            });
        }
        if raw_input {
            for (h, name) in crate::hid::DEVICES {
                devices.push(Device {
                    kind: Kind::RawInput(*h),
                    name: crate::ndr::w(name),
                });
            }
        }
        DevHost {
            devices,
            mount,
            nsi,
            files: BTreeMap::new(),
            next_file: FILE_PTR_BASE,
            pending: BTreeMap::new(),
            echoes: BTreeMap::new(),
            next_token: IRP_PTR_BASE,
        }
    }

    /// The pointer wineserver associates with device `i` (create_device's user_ptr).
    pub fn device_ptr(i: usize) -> u64 {
        DEVICE_PTR_BASE + 16 * i as u64
    }

    fn device_of_ptr(&self, ptr: u64) -> Option<usize> {
        let off = ptr.checked_sub(DEVICE_PTR_BASE)?;
        let i = (off % 16 == 0).then_some(off / 16)? as usize;
        (i < self.devices.len()).then_some(i)
    }

    #[cfg(test)]
    pub fn open_files(&self) -> usize {
        self.files.len()
    }

    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Handle one request. `data` is the request's input data; `irp` is the server
    /// handle of the IRP (kept for pending requests); `size` answers free-space queries
    /// for a drive letter.
    pub fn dispatch(
        &mut self,
        call: Call,
        data: &[u8],
        irp: u32,
        size: &mut dyn FnMut(u8) -> Result<SizeInfo, u32>,
    ) -> Action {
        match call {
            Call::Create { device, .. } => match self.device_of_ptr(device) {
                Some(i) if self.files.len() < MAX_FILES => {
                    let ptr = self.next_file;
                    self.next_file += 16;
                    self.files.insert(ptr, i);
                    Action::Open { ptr }
                }
                Some(_) => Action::Reply(Outcome::status(STATUS_INSUFFICIENT_RESOURCES)),
                None => Action::Reply(Outcome::status(STATUS_INVALID_PARAMETER)),
            },
            Call::Close { .. } => Action::Reply(Outcome::status(STATUS_SUCCESS)),
            Call::Free { obj } => {
                self.files.remove(&obj);
                // A freed file's IRPs were cancelled by wineserver first; complete any
                // left so their server objects are released.
                let left: Vec<u64> = self
                    .pending
                    .iter()
                    .filter(|(_, (_, f))| *f == obj)
                    .map(|(t, _)| *t)
                    .collect();
                let handles = left
                    .iter()
                    .filter_map(|t| {
                        self.echoes.remove(t);
                        self.pending.remove(t).map(|(h, _)| h)
                    })
                    .collect();
                Action::Complete { handles }
            }
            Call::Cancel { irp: token } => {
                self.echoes.remove(&token);
                Action::Complete {
                    handles: self
                        .pending
                        .remove(&token)
                        .map(|(h, _)| h)
                        .into_iter()
                        .collect(),
                }
            }
            Call::Read { file, .. } | Call::Write { file } | Call::Flush { file } => {
                if self.files.contains_key(&file) {
                    Action::Reply(Outcome::status(STATUS_INVALID_DEVICE_REQUEST))
                } else {
                    Action::Reply(Outcome::status(STATUS_INVALID_HANDLE))
                }
            }
            Call::Volume {
                file,
                class,
                out_size,
            } => {
                let Some(&dev) = self.files.get(&file) else {
                    return Action::Reply(Outcome::status(STATUS_INVALID_HANDLE));
                };
                match self.devices[dev].kind {
                    Kind::Disk(d) => {
                        Action::Reply(self.mount.disk_volume(d, class, out_size, &mut *size))
                    }
                    _ => Action::Reply(Outcome::status(STATUS_INVALID_DEVICE_REQUEST)),
                }
            }
            Call::Ioctl {
                file,
                code,
                out_size,
            } => {
                let Some(&dev) = self.files.get(&file) else {
                    return Action::Reply(Outcome::status(STATUS_INVALID_HANDLE));
                };
                let Some(buf) = IoctlBuf::split(code, data, out_size) else {
                    return Action::Reply(Outcome::status(STATUS_INVALID_PARAMETER));
                };
                match self.devices[dev].kind {
                    Kind::MountMgr => Action::Reply(self.mount.ioctl(code, buf)),
                    Kind::Disk(d) => {
                        let s = if code == crate::mountmgr::IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS {
                            self.mount
                                .disks
                                .get(d)
                                .and_then(|disk| disk.volume)
                                .and_then(|v| self.mount.volumes.get(v))
                                .and_then(|v| size(v.letter).ok())
                        } else {
                            None
                        };
                        Action::Reply(self.mount.disk_ioctl(d, code, buf, s))
                    }
                    Kind::Nsi if code == IOCTL_NSIPROXY_WINE_CHANGE_NOTIFICATION => {
                        if !Nsi::notification_ok(buf.input) {
                            Action::Reply(Outcome::status(STATUS_INVALID_PARAMETER))
                        } else if self.pending.len() >= MAX_PENDING {
                            Action::Reply(Outcome::status(STATUS_INSUFFICIENT_RESOURCES))
                        } else {
                            let token = self.next_token;
                            self.next_token += 16;
                            self.pending.insert(token, (irp, file));
                            Action::Pend { token }
                        }
                    }
                    Kind::Nsi if code == IOCTL_NSIPROXY_WINE_ICMP_ECHO => {
                        match self.nsi.icmp_echo(buf.input, buf.out.len()) {
                            Echo::Now(o) => Action::Reply(o),
                            Echo::Later { .. }
                                if self.pending.len() >= MAX_PENDING
                                    || self.echoes.len() >= MAX_ECHOES =>
                            {
                                Action::Reply(Outcome::status(STATUS_INSUFFICIENT_RESOURCES))
                            }
                            Echo::Later { after_ms, result } => {
                                let token = self.next_token;
                                self.next_token += 16;
                                self.pending.insert(token, (irp, file));
                                let due = Instant::now() + Duration::from_millis(after_ms.into());
                                self.echoes.insert(token, (due, result));
                                Action::Pend { token }
                            }
                        }
                    }
                    Kind::Nsi => Action::Reply(self.nsi.ioctl(code, buf)),
                    Kind::RawInput(h) => {
                        let o = crate::hid::ioctl(h, code, buf);
                        let Outcome::Done { status, .. } = &o;
                        if *status == crate::devproto::STATUS_NOT_SUPPORTED {
                            crate::log::gap_once("rawinput", &format!("ioctl {code:#x}"));
                        }
                        Action::Reply(o)
                    }
                }
            }
        }
    }

    /// A pending IRP could not be reported as pending (the server refused): forget it.
    /// An ICMP echo is kept: the server may have taken the pending report before the call
    /// failed, and a synchronous IcmpSendEcho waits for it without a timeout; completing a
    /// handle the server did not keep just fails.
    pub fn drop_pending(&mut self, token: u64) {
        if !self.echoes.contains_key(&token) {
            self.pending.remove(&token);
        }
    }

    /// The ICMP echoes due at `now`: (server handle of the IRP, result to complete it
    /// with). Only call this after the server was told they are pending (the
    /// get_next_device_request following their dispatch).
    pub fn due_echoes(&mut self, now: Instant) -> Vec<(u32, Outcome)> {
        let due: Vec<u64> = self
            .echoes
            .iter()
            .filter(|(_, (at, _))| *at <= now)
            .map(|(t, _)| *t)
            .collect();
        due.into_iter()
            .filter_map(|t| {
                let (_, result) = self.echoes.remove(&t)?;
                let (h, _) = self.pending.remove(&t)?;
                Some((h, result))
            })
            .collect()
    }

    /// How long the request thread may wait before the next echo is due (None: none).
    pub fn next_echo_in(&self, now: Instant) -> Option<Duration> {
        self.echoes
            .values()
            .map(|(at, _)| at.saturating_duration_since(now))
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devproto::{STATUS_CANCELLED, STATUS_NOT_SUPPORTED};
    use crate::nsi::NetView;

    fn host() -> DevHost {
        DevHost::new(MountMgr::new(b"c"), Nsi::new(NetView::sandbox(0)), true)
    }

    fn nosize(_: u8) -> Result<SizeInfo, u32> {
        Err(STATUS_NOT_SUPPORTED)
    }

    fn open(h: &mut DevHost, dev: usize) -> u64 {
        let a = h.dispatch(
            Call::Create {
                device: DevHost::device_ptr(dev),
                file: 0x40,
                access: 0,
                options: 0,
            },
            &[],
            0x44,
            &mut nosize,
        );
        match a {
            Action::Open { ptr } => ptr,
            a => panic!("{a:?}"),
        }
    }

    #[test]
    fn devices_files_and_routing() {
        let mut h = host();
        let names: Vec<String> = h.devices.iter().map(|d| crate::ndr::s(&d.name)).collect();
        assert_eq!(
            names[..4],
            [
                "\\Device\\MountPointManager",
                "\\Device\\Nsi",
                "\\Device\\Harddisk0",
                "\\Device\\HarddiskVolume1"
            ]
        );
        assert_eq!(h.devices.len(), 6);
        let mm = open(&mut h, 0);
        let vol = open(&mut h, 3);
        assert_ne!(mm, vol);
        assert_eq!(h.open_files(), 2);
        // A query on the volume device, an ioctl on the manager.
        let a = h.dispatch(
            Call::Volume {
                file: vol,
                class: 1,
                out_size: 544,
            },
            &[],
            1,
            &mut nosize,
        );
        assert!(matches!(
            a,
            Action::Reply(Outcome::Done {
                status: 0,
                info: 18,
                ..
            })
        ));
        let mut q = vec![0u8; 32];
        q[24] = b'c';
        let a = h.dispatch(
            Call::Ioctl {
                file: mm,
                code: crate::mountmgr::IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE,
                out_size: 512,
            },
            &q,
            1,
            &mut nosize,
        );
        assert!(matches!(
            a,
            Action::Reply(Outcome::Done {
                status: 0,
                info: 34,
                ..
            })
        ));
        // Unknown file / device pointers; reads.
        let a = h.dispatch(
            Call::Ioctl {
                file: 0x77,
                code: 0,
                out_size: 0,
            },
            &[],
            1,
            &mut nosize,
        );
        assert_eq!(a, Action::Reply(Outcome::status(STATUS_INVALID_HANDLE)));
        let a = h.dispatch(
            Call::Create {
                device: DevHost::device_ptr(99),
                file: 1,
                access: 0,
                options: 0,
            },
            &[],
            1,
            &mut nosize,
        );
        assert_eq!(a, Action::Reply(Outcome::status(STATUS_INVALID_PARAMETER)));
        let a = h.dispatch(
            Call::Create {
                device: DevHost::device_ptr(0) + 3,
                file: 1,
                access: 0,
                options: 0,
            },
            &[],
            1,
            &mut nosize,
        );
        assert_eq!(a, Action::Reply(Outcome::status(STATUS_INVALID_PARAMETER)));
        let a = h.dispatch(
            Call::Read {
                file: mm,
                out_size: 4,
            },
            &[],
            1,
            &mut nosize,
        );
        assert_eq!(
            a,
            Action::Reply(Outcome::status(STATUS_INVALID_DEVICE_REQUEST))
        );
        let a = h.dispatch(
            Call::Volume {
                file: mm,
                class: 1,
                out_size: 64,
            },
            &[],
            1,
            &mut nosize,
        );
        assert_eq!(
            a,
            Action::Reply(Outcome::status(STATUS_INVALID_DEVICE_REQUEST))
        );
        // Huge output buffers are refused before allocating.
        let a = h.dispatch(
            Call::Ioctl {
                file: mm,
                code: 0x6d0008,
                out_size: u32::MAX,
            },
            &[],
            1,
            &mut nosize,
        );
        assert_eq!(a, Action::Reply(Outcome::status(STATUS_INVALID_PARAMETER)));
        // Close, then free.
        assert_eq!(
            h.dispatch(Call::Close { file: mm }, &[], 1, &mut nosize),
            Action::Reply(Outcome::status(0))
        );
        assert_eq!(
            h.dispatch(Call::Free { obj: mm }, &[], 0, &mut nosize),
            Action::Complete { handles: vec![] }
        );
        assert_eq!(h.open_files(), 1);
    }

    #[test]
    fn change_notifications_pend_until_cancelled() {
        let mut h = host();
        let nsi = open(&mut h, 1);
        let req = [0u8; 48];
        let notify = Call::Ioctl {
            file: nsi,
            code: IOCTL_NSIPROXY_WINE_CHANGE_NOTIFICATION,
            out_size: 0,
        };
        let Action::Pend { token } = h.dispatch(notify, &req, 0x80, &mut nosize) else {
            panic!()
        };
        let Action::Pend { token: t2 } = h.dispatch(notify, &req, 0x84, &mut nosize) else {
            panic!()
        };
        assert_eq!(h.pending_count(), 2);
        assert_eq!(
            h.dispatch(Call::Cancel { irp: token }, &[], 0, &mut nosize),
            Action::Complete {
                handles: vec![0x80]
            }
        );
        // A second cancel of the same IRP (or of an unknown one) completes nothing.
        assert_eq!(
            h.dispatch(Call::Cancel { irp: token }, &[], 0, &mut nosize),
            Action::Complete { handles: vec![] }
        );
        // Freeing the file completes what it still had.
        assert_eq!(
            h.dispatch(Call::Free { obj: nsi }, &[], 0, &mut nosize),
            Action::Complete {
                handles: vec![0x84]
            }
        );
        assert_eq!(h.pending_count(), 0);
        let _ = (t2, STATUS_CANCELLED);
        // Malformed and too many.
        let nsi = open(&mut h, 1);
        assert_eq!(
            h.dispatch(notify_for(nsi), &[0; 8], 1, &mut nosize),
            Action::Reply(Outcome::status(STATUS_INVALID_PARAMETER))
        );
        for i in 0..MAX_PENDING as u32 {
            assert!(matches!(
                h.dispatch(notify_for(nsi), &req, i, &mut nosize),
                Action::Pend { .. }
            ));
        }
        assert_eq!(
            h.dispatch(notify_for(nsi), &req, 9, &mut nosize),
            Action::Reply(Outcome::status(STATUS_INSUFFICIENT_RESOURCES))
        );
    }

    /// An echo to 127.0.0.1 pends and is due at once; one to another host is due after
    /// its timeout; a cancelled one is never completed as an echo.
    #[test]
    fn icmp_echoes_pend_then_complete_when_due() {
        let mut h = host();
        let nsi = open(&mut h, 1);
        let echo = |dst: [u8; 4], timeout: u32| {
            let mut q = vec![0u8; 84 + 4];
            q[0..2].copy_from_slice(&2u16.to_le_bytes());
            q[28..30].copy_from_slice(&2u16.to_le_bytes());
            q[32..36].copy_from_slice(&dst);
            q[64] = 64;
            q[72..76].copy_from_slice(&4u32.to_le_bytes());
            q[76..80].copy_from_slice(&timeout.to_le_bytes());
            q[84..88].copy_from_slice(b"ping");
            q
        };
        let call = Call::Ioctl {
            file: nsi,
            code: IOCTL_NSIPROXY_WINE_ICMP_ECHO,
            out_size: 100,
        };
        let t0 = Instant::now();
        let Action::Pend { .. } = h.dispatch(call, &echo([127, 0, 0, 1], 1000), 0x80, &mut nosize)
        else {
            panic!()
        };
        let Action::Pend { .. } = h.dispatch(call, &echo([10, 0, 0, 1], 5000), 0x84, &mut nosize)
        else {
            panic!()
        };
        let Action::Pend { token } = h.dispatch(call, &echo([10, 0, 0, 2], 1), 0x88, &mut nosize)
        else {
            panic!()
        };
        assert_eq!(h.pending_count(), 3);
        assert_eq!(
            h.dispatch(Call::Cancel { irp: token }, &[], 0, &mut nosize),
            Action::Complete {
                handles: vec![0x88]
            }
        );
        let now = h.due_echoes(Instant::now());
        assert_eq!(now.len(), 1);
        let (irp, Outcome::Done { status, info, out }) = &now[0];
        assert_eq!((*irp, *status, *info), (0x80, STATUS_SUCCESS, 44));
        assert_eq!(&out[40..], b"ping");
        let wait = h.next_echo_in(Instant::now()).unwrap();
        assert!(wait > Duration::from_millis(4000) && wait <= Duration::from_millis(5000));
        let later = h.due_echoes(t0 + Duration::from_secs(6));
        assert_eq!(
            later.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![0x84]
        );
        assert_eq!(h.pending_count(), 0);
        assert_eq!(h.next_echo_in(Instant::now()), None);
        // A wildcard destination fails at once.
        assert_eq!(
            h.dispatch(call, &echo([0; 4], 1), 0x8c, &mut nosize),
            Action::Reply(Outcome::status(
                crate::icmp::STATUS_INVALID_ADDRESS_WILDCARD
            ))
        );
        // A failed pending report keeps an echo (it still completes when due).
        let Action::Pend { token } = h.dispatch(call, &echo([127, 0, 0, 1], 1), 0x90, &mut nosize)
        else {
            panic!()
        };
        h.drop_pending(token);
        assert_eq!(h.due_echoes(Instant::now()).len(), 1);
        // Echoes have their own cap below MAX_PENDING.
        for i in 0..MAX_ECHOES as u32 {
            assert!(matches!(
                h.dispatch(call, &echo([10, 0, 0, 1], 60_000), i, &mut nosize),
                Action::Pend { .. }
            ));
        }
        assert_eq!(
            h.dispatch(call, &echo([10, 0, 0, 1], 60_000), 9, &mut nosize),
            Action::Reply(Outcome::status(STATUS_INSUFFICIENT_RESOURCES))
        );
    }

    fn notify_for(file: u64) -> Call {
        Call::Ioctl {
            file,
            code: IOCTL_NSIPROXY_WINE_CHANGE_NOTIFICATION,
            out_size: 0,
        }
    }

    /// Every device, every IOCTL / volume class the devices know plus random ones, random
    /// input of every length up to 300 bytes and assorted output sizes: no panic, and the
    /// output never exceeds what the client asked for.
    #[test]
    fn hostile_requests_never_panic() {
        let mut h = host();
        let files: Vec<u64> = (0..h.devices.len()).map(|d| open(&mut h, d)).collect();
        let codes = [
            crate::mountmgr::IOCTL_MOUNTMGR_QUERY_POINTS,
            crate::mountmgr::IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE,
            crate::mountmgr::IOCTL_MOUNTMGR_QUERY_DHCP_REQUEST_PARAMS,
            crate::mountmgr::IOCTL_MOUNTMGR_QUERY_AUTO_MOUNT,
            crate::mountmgr::IOCTL_MOUNTMGR_SET_AUTO_MOUNT,
            crate::mountmgr::IOCTL_MOUNTMGR_READ_CREDENTIAL,
            crate::mountmgr::IOCTL_STORAGE_QUERY_PROPERTY,
            crate::mountmgr::IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            crate::mountmgr::IOCTL_STORAGE_GET_DEVICE_NUMBER,
            crate::mountmgr::IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            crate::nsi::IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
            crate::nsi::IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
            crate::nsi::IOCTL_NSIPROXY_WINE_GET_PARAMETER,
            crate::nsi::IOCTL_NSIPROXY_WINE_ICMP_ECHO,
            crate::hid::IOCTL_HID_GET_WINE_RAWINPUT_HANDLE,
            0xb0193, // METHOD_NEITHER
            0x12_3456,
        ];
        let mut seed = 0x9e37_79b9u32;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut sizes = |_: u8| Ok(SizeInfo::default());
        for len in 0..300usize {
            let data: Vec<u8> = (0..len).map(|_| rnd() as u8).collect();
            for &f in &files {
                for &code in &codes {
                    for out_size in [0u32, 3, 8, 32, 64, 1024, rnd() % 5000] {
                        let a = h.dispatch(
                            Call::Ioctl {
                                file: f,
                                code,
                                out_size,
                            },
                            &data,
                            1,
                            &mut sizes,
                        );
                        if let Action::Reply(Outcome::Done { out, .. }) = a {
                            assert!(out.len() <= out_size as usize, "{code:#x}");
                        }
                    }
                }
                let class = rnd() % 12;
                let out_size = rnd() % 1200;
                if let Action::Reply(Outcome::Done { out, .. }) = h.dispatch(
                    Call::Volume {
                        file: f,
                        class,
                        out_size,
                    },
                    &data,
                    1,
                    &mut sizes,
                ) {
                    assert!(out.len() <= out_size as usize);
                }
            }
        }
    }

    #[test]
    fn raw_input_devices_answer_win32u() {
        let mut h = host();
        let mouse = open(&mut h, 4);
        let kbd = open(&mut h, 5);
        for (f, want) in [(mouse, 1u32), (kbd, 2)] {
            let a = h.dispatch(
                Call::Ioctl {
                    file: f,
                    code: crate::hid::IOCTL_HID_GET_WINE_RAWINPUT_HANDLE,
                    out_size: 4,
                },
                &[],
                1,
                &mut nosize,
            );
            assert_eq!(
                a,
                Action::Reply(Outcome::Done {
                    status: 0,
                    info: 4,
                    out: want.to_le_bytes().to_vec()
                })
            );
        }
        let no_hid = DevHost::new(MountMgr::new(b"c"), Nsi::new(NetView::sandbox(0)), false);
        assert_eq!(no_hid.devices.len(), 4);
    }
}
