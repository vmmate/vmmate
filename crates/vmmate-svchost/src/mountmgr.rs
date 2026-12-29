// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/mountmgr.sys/mountmgr.c
//   Copyright 2008 Alexandre Julliard
// - dlls/mountmgr.sys/device.c
//   Copyright 2006 Alexandre Julliard
// - include/ddk/mountmgr.h
//   Copyright 2007 Alexandre Julliard
//! The mount manager and its disk devices, in place of Wine's mountmgr.sys: drive letters
//! and volumes as the environment's own drives (its `dosdevices`), never the host's.
//!
//! What clients use (rust-services phase 1 trace, Wine 11 sources):
//! - ntdll's volume information (`FileFsVolumeInformation`, `FileFsAttributeInformation`,
//!   `FileIdInformation` on files) and kernelbase's drive type ask
//!   `IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE` by drive letter (10 of the 19 suite apps);
//! - `GetVolumeInformationW("C:\\")` opens `\??\C:` (a symlink to `\Device\HarddiskVolume1`)
//!   and queries the volume device (`harddisk_query_volume`), plus
//!   `IOCTL_STORAGE_QUERY_PROPERTY` on it;
//! - `GetVolumeNameForVolumeMountPointW` asks `IOCTL_MOUNTMGR_QUERY_POINTS`;
//! - dhcpcsvc asks `IOCTL_MOUNTMGR_QUERY_DHCP_REQUEST_PARAMS` (answered "no DHCP": the
//!   sandbox has no network interface with DHCP).
//!
//! Differences from Wine's driver, on purpose (sandbox): no host disks or removable media
//! (Wine's DiskArbitration watcher put mounted host volumes, e.g. `/Volumes/<dmg>`, in
//! every environment as D:, E:...), no serial/parallel ports, credentials are not read
//! from or written to the macOS keychain (`NOT_SUPPORTED` makes advapi32 keep them in the
//! environment's registry), and drive / shell-folder definitions are refused.
//!
//! Volume identity matches Wine's for the same drives: GUID `{00000000-...-0000000000XX}`
//! (XX = 'A' + drive), serial from the GUID's last bytes, NTFS, no label, `DRIVE_FIXED`,
//! so a serial-based check in an app sees the same values under every profile.

use crate::devproto::{
    IoctlBuf, Le, Outcome, Put, STATUS_ACCESS_DENIED, STATUS_BAD_DEVICE_TYPE,
    STATUS_BUFFER_OVERFLOW, STATUS_BUFFER_TOO_SMALL, STATUS_INFO_LENGTH_MISMATCH,
    STATUS_INVALID_DEVICE_REQUEST, STATUS_INVALID_PARAMETER, STATUS_NO_SUCH_DEVICE,
    STATUS_NOT_SUPPORTED, STATUS_SUCCESS,
};
use crate::ndr::w;
use std::sync::atomic::{AtomicU32, Ordering};

/// MOUNTMGR_AUTO_MOUNT_STATE: 1 = enabled (Windows' default), 0 = disabled.
static AUTO_MOUNT: AtomicU32 = AtomicU32::new(1);

/// IOCTL_MOUNTMGR_QUERY_AUTO_MOUNT (4-byte state out) / IOCTL_MOUNTMGR_SET_AUTO_MOUNT (4-byte
/// state in, 0 or 1) against `state`.
fn auto_mount(code: u32, input: &[u8], out: &mut [u8], state: &AtomicU32) -> (u32, u32) {
    if code == IOCTL_MOUNTMGR_QUERY_AUTO_MOUNT {
        if out.len() < 4 {
            return (STATUS_INVALID_PARAMETER, 0);
        }
        Put(out).u32(0, state.load(Ordering::Relaxed));
        return (STATUS_SUCCESS, 4);
    }
    match input.u32_at(0) {
        Some(s @ (0 | 1)) => {
            state.store(s, Ordering::Relaxed);
            (STATUS_SUCCESS, 0)
        }
        _ => (STATUS_INVALID_PARAMETER, 0),
    }
}

const fn ctl(dev: u32, func: u32, method: u32, access: u32) -> u32 {
    (dev << 16) | (access << 14) | (func << 2) | method
}
const MOUNTMGR: u32 = 0x6d;
pub const IOCTL_MOUNTMGR_QUERY_POINTS: u32 = ctl(MOUNTMGR, 2, 0, 0);
pub const IOCTL_MOUNTMGR_QUERY_AUTO_MOUNT: u32 = ctl(MOUNTMGR, 15, 0, 0);
pub const IOCTL_MOUNTMGR_SET_AUTO_MOUNT: u32 = ctl(MOUNTMGR, 16, 0, 3);
pub const IOCTL_MOUNTMGR_DEFINE_UNIX_DRIVE: u32 = ctl(MOUNTMGR, 32, 0, 3);
pub const IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE: u32 = ctl(MOUNTMGR, 33, 0, 1);
pub const IOCTL_MOUNTMGR_DEFINE_SHELL_FOLDER: u32 = ctl(MOUNTMGR, 34, 0, 3);
pub const IOCTL_MOUNTMGR_QUERY_SHELL_FOLDER: u32 = ctl(MOUNTMGR, 35, 0, 1);
pub const IOCTL_MOUNTMGR_READ_CREDENTIAL: u32 = ctl(MOUNTMGR, 48, 0, 1);
pub const IOCTL_MOUNTMGR_WRITE_CREDENTIAL: u32 = ctl(MOUNTMGR, 49, 0, 2);
pub const IOCTL_MOUNTMGR_DELETE_CREDENTIAL: u32 = ctl(MOUNTMGR, 50, 0, 2);
pub const IOCTL_MOUNTMGR_ENUMERATE_CREDENTIALS: u32 = ctl(MOUNTMGR, 51, 0, 1);
pub const IOCTL_MOUNTMGR_QUERY_DHCP_REQUEST_PARAMS: u32 = ctl(MOUNTMGR, 64, 0, 3);
pub const IOCTL_MOUNTMGR_QUERY_SYMBOL_FILE: u32 = ctl(MOUNTMGR, 80, 0, 1);

pub const IOCTL_DISK_GET_DRIVE_GEOMETRY: u32 = 0x0007_0000;
pub const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00a0;
pub const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002d_1080;
pub const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002d_1400;
pub const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;
pub const IOCTL_CDROM_READ_TOC: u32 = 0x0002_4000;
const FILE_DEVICE_DISK_FILE_SYSTEM: u32 = 8;
const FILE_DEVICE_IS_MOUNTED: u32 = 0x20;

/// The NTFS volume FSCTLs a raw-volume indexer (Everything, WizTree, backup tools) sends
/// to `\\.\C:`: named in the gap report. The volumes are host directories (APFS), so
/// there is no MFT or change journal to serve; a host-event-backed journal is the
/// follow-up.
fn fsctl_name(code: u32) -> Option<&'static str> {
    Some(match code {
        0x0009_0064 => "FSCTL_GET_NTFS_VOLUME_DATA",
        0x0009_0068 => "FSCTL_GET_NTFS_FILE_RECORD",
        0x0009_00b3 => "FSCTL_ENUM_USN_DATA",
        0x0009_00bb => "FSCTL_READ_USN_JOURNAL",
        0x0009_00e7 => "FSCTL_CREATE_USN_JOURNAL",
        0x0009_00f4 => "FSCTL_QUERY_USN_JOURNAL",
        0x0009_00f8 => "FSCTL_DELETE_USN_JOURNAL",
        0x0009_0018 => "FSCTL_LOCK_VOLUME",
        0x0009_001c => "FSCTL_UNLOCK_VOLUME",
        0x0009_0028 => "FSCTL_IS_VOLUME_MOUNTED",
        0x0009_0073 => "FSCTL_GET_RETRIEVAL_POINTERS",
        0x0009_006f => "FSCTL_GET_VOLUME_BITMAP",
        _ => return None,
    })
}

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const FILE_DEVICE_DISK: u32 = 7;
const MOUNTMGR_FS_TYPE_NTFS: u32 = 0;
/// Wine pads unique ids to at least this many bytes.
const MIN_ID_LEN: usize = 4;

/// Free space of a volume, as `FileFsFullSizeInformation` reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SizeInfo {
    pub total_units: u64,
    pub caller_available_units: u64,
    pub actual_available_units: u64,
    pub sectors_per_unit: u32,
    pub bytes_per_sector: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disk {
    /// `\Device\HarddiskVolume1` etc.
    pub name: Vec<u16>,
    /// Extra symlink (`\??\PhysicalDrive0`).
    pub link: Option<Vec<u16>>,
    /// STORAGE_DEVICE_NUMBER: type, number, partition.
    pub devnum: [u32; 3],
    pub removable: bool,
    /// Index into `volumes` (none for the raw Harddisk0).
    pub volume: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Drive letter, b'a'..=b'z'.
    pub letter: u8,
    pub guid: [u8; 16],
    pub serial: u32,
    pub drive_type: u32,
    pub disk: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountPoint {
    pub link: Vec<u16>,
    pub device: Vec<u16>,
    pub id: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountMgr {
    pub disks: Vec<Disk>,
    pub volumes: Vec<Volume>,
    pub points: Vec<MountPoint>,
}

fn guid_string(g: &[u8; 16]) -> String {
    let d1 = u32::from_le_bytes(g[0..4].try_into().unwrap());
    let d2 = u16::from_le_bytes(g[4..6].try_into().unwrap());
    let d3 = u16::from_le_bytes(g[6..8].try_into().unwrap());
    format!(
        "{{{d1:08x}-{d2:04x}-{d3:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
        g[8], g[9], g[10], g[11], g[12], g[13], g[14], g[15]
    )
}

impl MountMgr {
    /// The devices for the environment's drives (`letters`: the existing dosdevices
    /// entries, lower case, any order). Like Wine: `\Device\Harddisk0` with no volume,
    /// then one volume device per drive (A:/B: as floppies, the rest as fixed volumes).
    pub fn new(letters: &[u8]) -> MountMgr {
        let mut letters: Vec<u8> = letters
            .iter()
            .map(u8::to_ascii_lowercase)
            .filter(u8::is_ascii_lowercase)
            .collect();
        letters.sort_unstable();
        letters.dedup();
        let mut m = MountMgr {
            disks: vec![Disk {
                name: w("\\Device\\Harddisk0"),
                link: Some(w("\\??\\PhysicalDrive0")),
                devnum: [FILE_DEVICE_DISK, 0, 0],
                removable: false,
                volume: None,
            }],
            volumes: Vec::new(),
            points: Vec::new(),
        };
        let (mut floppies, mut vols) = (0u32, 1u32);
        for l in letters {
            let floppy = l < b'c';
            let (name, devnum) = if floppy {
                floppies += 1;
                (
                    format!("\\Device\\Floppy{}", floppies - 1),
                    [FILE_DEVICE_DISK, floppies - 1, u32::MAX],
                )
            } else {
                vols += 1;
                (
                    format!("\\Device\\HarddiskVolume{}", vols - 1),
                    [FILE_DEVICE_DISK, 0, vols - 1],
                )
            };
            let mut guid = [0u8; 16];
            guid[15] = l.to_ascii_uppercase();
            let serial = u32::from_le_bytes(guid[12..16].try_into().unwrap());
            let disk = m.disks.len();
            let vol = m.volumes.len();
            m.disks.push(Disk {
                name: w(&name),
                link: None,
                devnum,
                removable: floppy,
                volume: Some(vol),
            });
            m.volumes.push(Volume {
                letter: l,
                guid,
                serial,
                drive_type: if floppy { DRIVE_REMOVABLE } else { DRIVE_FIXED },
                disk,
            });
            // The unique id: the drive itself (Wine uses the dosdevices link text, which
            // this process cannot read; nothing in the clients interprets it).
            let mut id = format!("{}:", l as char).into_bytes();
            id.resize(MIN_ID_LEN, 0);
            for link in [
                format!("\\??\\Volume{}", guid_string(&guid)),
                format!("\\DosDevices\\{}:", l.to_ascii_uppercase() as char),
            ] {
                m.points.push(MountPoint {
                    link: w(&link),
                    device: w(&name),
                    id: id.clone(),
                });
            }
        }
        m
    }

    /// Every object-manager symlink the devices need: (link, target).
    pub fn symlinks(&self) -> Vec<(Vec<u16>, Vec<u16>)> {
        let mut v = vec![(
            w("\\??\\MountPointManager"),
            w("\\Device\\MountPointManager"),
        )];
        for d in &self.disks {
            if let Some(l) = &d.link {
                v.push((l.clone(), d.name.clone()));
            }
        }
        for p in &self.points {
            v.push((p.link.clone(), p.device.clone()));
        }
        v
    }

    /// `HKLM\System\MountedDevices` values (volatile, as Wine writes them).
    pub fn mounted_devices(&self) -> Vec<(Vec<u16>, Vec<u8>)> {
        self.points
            .iter()
            .map(|p| (p.link.clone(), p.id.clone()))
            .collect()
    }

    fn volume_by_letter(&self, letter: u16) -> Option<&Volume> {
        self.volumes.iter().find(|v| u16::from(v.letter) == letter)
    }

    /// An IOCTL on `\Device\MountPointManager`.
    pub fn ioctl(&self, code: u32, mut b: IoctlBuf) -> Outcome {
        let insize = b.input.len();
        let (status, info) = match code {
            IOCTL_MOUNTMGR_QUERY_POINTS => self.query_points(b.input, &mut b.out),
            IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE => {
                if insize < 32 {
                    (STATUS_INVALID_PARAMETER, 0)
                } else {
                    self.query_unix_drive(b.input, &mut b.out)
                }
            }
            IOCTL_MOUNTMGR_QUERY_DHCP_REQUEST_PARAMS => {
                if insize < 36 {
                    (STATUS_INVALID_PARAMETER, 0)
                } else {
                    dhcp_request_params(b.input, &mut b.out)
                }
            }
            // Automatic mounting of new volumes (MOUNTMGR_AUTO_MOUNT_STATE, 1 = enabled, as on
            // Windows): Rufus asks at start and restores it at exit. The environment has no
            // removable media, so the state is only remembered for this service's life.
            IOCTL_MOUNTMGR_QUERY_AUTO_MOUNT | IOCTL_MOUNTMGR_SET_AUTO_MOUNT => {
                auto_mount(code, b.input, &mut b.out, &AUTO_MOUNT)
            }
            // advapi32 keeps credentials in the environment's registry when the mount
            // manager has no store: never the user's keychain.
            IOCTL_MOUNTMGR_READ_CREDENTIAL
            | IOCTL_MOUNTMGR_WRITE_CREDENTIAL
            | IOCTL_MOUNTMGR_DELETE_CREDENTIAL
            | IOCTL_MOUNTMGR_ENUMERATE_CREDENTIALS
            | IOCTL_MOUNTMGR_QUERY_SHELL_FOLDER
            | IOCTL_MOUNTMGR_QUERY_SYMBOL_FILE => (STATUS_NOT_SUPPORTED, 0),
            // Mapping host paths into the environment is the controller's decision.
            IOCTL_MOUNTMGR_DEFINE_UNIX_DRIVE | IOCTL_MOUNTMGR_DEFINE_SHELL_FOLDER => {
                crate::log::gap_once("mountmgr", &format!("ioctl {code:#x} (refused)"));
                (STATUS_ACCESS_DENIED, 0)
            }
            _ => {
                crate::log::gap_once("mountmgr", &format!("ioctl {code:#x}"));
                (STATUS_NOT_SUPPORTED, 0)
            }
        };
        b.finish(status, info)
    }

    /// IOCTL_MOUNTMGR_QUERY_POINTS: the mount points matching the given link / unique id /
    /// device name (each optional).
    fn query_points(&self, input: &[u8], out: &mut [u8]) -> (u32, u32) {
        let field = |off: usize, len_off: usize| -> Option<(usize, usize)> {
            Some((input.u32_at(off)? as usize, input.u16_at(len_off)? as usize))
        };
        let (Some(link), Some(id), Some(dev)) = (field(0, 4), field(8, 12), field(16, 20)) else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        if input.len() < 24 || out.len() < 32 {
            return (STATUS_INVALID_PARAMETER, 0);
        }
        let get = |(off, len): (usize, usize)| -> Option<Option<&[u8]>> {
            if off == 0 {
                return Some(None);
            }
            input.get(off..off.checked_add(len)?).map(Some)
        };
        let (Some(link), Some(id), Some(dev)) = (get(link), get(id), get(dev)) else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        let utf16_eq = |want: &[u8], have: &[u16]| {
            want.len() == have.len() * 2
                && want
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(have)
                    .all(|(c, h)| crate::ndr::eq_icase(&[u16::from_le_bytes(*c)], &[*h]))
        };
        let matches: Vec<&MountPoint> = self
            .points
            .iter()
            .filter(|p| {
                link.is_none_or(|l| utf16_eq(l, &p.link))
                    && dev.is_none_or(|d| utf16_eq(d, &p.device))
                    && id.is_none_or(|i| i == p.id.as_slice())
            })
            .collect();
        let mut size = 0usize;
        for p in &matches {
            size += p.device.len() * 2 + p.link.len() * 2 + p.id.len();
            size = size.next_multiple_of(2);
        }
        let mut pos = 8 + 24 * matches.len();
        size += pos;
        let mut o = Put(out);
        if size > o.0.len() {
            o.u32(0, size as u32);
            return (STATUS_BUFFER_OVERFLOW, 4);
        }
        o.0.fill(0);
        o.u32(4, matches.len() as u32);
        for (i, p) in matches.iter().enumerate() {
            let e = 8 + 24 * i;
            let dev: Vec<u8> = p.device.iter().flat_map(|c| c.to_le_bytes()).collect();
            let link: Vec<u8> = p.link.iter().flat_map(|c| c.to_le_bytes()).collect();
            o.u32(e + 16, pos as u32);
            o.u16(e + 20, dev.len() as u16);
            o.bytes(pos, &dev);
            pos += dev.len();
            o.u32(e, pos as u32);
            o.u16(e + 4, link.len() as u16);
            o.bytes(pos, &link);
            pos += link.len();
            o.u32(e + 8, pos as u32);
            o.u16(e + 12, p.id.len() as u16);
            o.bytes(pos, &p.id);
            pos += p.id.len();
            pos = pos.next_multiple_of(2);
        }
        o.u32(0, pos as u32);
        (STATUS_SUCCESS, pos as u32)
    }

    /// IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE (struct mountmgr_unix_drive, 32 bytes, then the
    /// label). Drives are found by letter; by unix device number there is nothing (no
    /// volume here is backed by a host device).
    fn query_unix_drive(&self, input: &[u8], out: &mut [u8]) -> (u32, u32) {
        let Some(raw) = input.u16_at(24) else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        let letter = if (u16::from(b'A')..=u16::from(b'Z')).contains(&raw) {
            raw + 32
        } else {
            raw
        };
        if letter != 0 && !(u16::from(b'a')..=u16::from(b'z')).contains(&letter) {
            return (STATUS_INVALID_PARAMETER, 0);
        }
        let Some(v) = (if letter != 0 {
            self.volume_by_letter(letter)
        } else {
            None
        }) else {
            return (STATUS_NO_SUCH_DEVICE, 0);
        };
        // The system buffer is max(in, out) long: the driver writes the header even when
        // the caller's output is shorter, and only `out` bytes travel back.
        let mut buf = vec![0u8; input.len().max(out.len()).max(32)];
        let size = 32 + 2; // header + empty label
        let mut o = Put(&mut buf);
        o.u32(0, size as u32);
        o.u32(4, v.drive_type);
        o.u32(8, MOUNTMGR_FS_TYPE_NTFS);
        o.u32(12, v.serial);
        o.u64(16, 0);
        o.u16(24, letter);
        let mut end = 32;
        if end + 2 <= out.len() {
            o.u16(30, 32); // label_offset: "" at 32
            end += 2;
        }
        let n = out.len().min(buf.len());
        out[..n].copy_from_slice(&buf[..n]);
        let status = if size > out.len() {
            STATUS_BUFFER_OVERFLOW
        } else {
            STATUS_SUCCESS
        };
        (status, end as u32)
    }

    /// An IOCTL on a disk device.
    pub fn disk_ioctl(
        &self,
        disk: usize,
        code: u32,
        mut b: IoctlBuf,
        size: Option<SizeInfo>,
    ) -> Outcome {
        let Some(d) = self.disks.get(disk) else {
            return b.finish(STATUS_INVALID_DEVICE_REQUEST, 0);
        };
        let outlen = b.out.len();
        let mut o = Put(&mut b.out);
        let (status, info) = match code {
            IOCTL_DISK_GET_DRIVE_GEOMETRY | IOCTL_DISK_GET_DRIVE_GEOMETRY_EX => {
                let mut g = [0u8; 40];
                let mut p = Put(&mut g);
                p.u64(0, 10000);
                p.u32(8, if d.removable { 11 } else { 12 }); // RemovableMedia / FixedMedia
                p.u32(12, 255);
                p.u32(16, 63);
                p.u32(20, 512);
                let n = if code == IOCTL_DISK_GET_DRIVE_GEOMETRY {
                    24
                } else {
                    p.u64(24, 10000 * 255 * 63 * 512);
                    40
                };
                let n = n.min(outlen);
                o.bytes(0, &g[..n]);
                (STATUS_SUCCESS, n as u32)
            }
            IOCTL_STORAGE_GET_DEVICE_NUMBER => {
                let mut g = [0u8; 12];
                let mut p = Put(&mut g);
                for (i, v) in d.devnum.iter().enumerate() {
                    p.u32(4 * i, *v);
                }
                let n = 12.min(outlen);
                o.bytes(0, &g[..n]);
                (STATUS_SUCCESS, n as u32)
            }
            IOCTL_CDROM_READ_TOC => (STATUS_INVALID_DEVICE_REQUEST, 0),
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS => {
                if outlen < 32 {
                    (STATUS_INVALID_PARAMETER, 0)
                } else {
                    o.0.fill(0);
                    o.u32(0, 1);
                    o.u32(8, d.devnum[1]);
                    let len = size.map_or(0, |s| {
                        s.total_units
                            .saturating_mul(u64::from(s.sectors_per_unit))
                            .saturating_mul(u64::from(s.bytes_per_sector))
                    });
                    o.u64(24, len);
                    (STATUS_SUCCESS, 32)
                }
            }
            IOCTL_STORAGE_QUERY_PROPERTY => query_property(b.input, &mut o),
            _ => {
                let what = match fsctl_name(code) {
                    Some(n) => format!("ioctl {code:#x} ({n})"),
                    None => format!("ioctl {code:#x}"),
                };
                crate::log::gap_once("harddisk", &what);
                (STATUS_NOT_SUPPORTED, 0)
            }
        };
        b.finish(status, info)
    }

    /// `NtQueryVolumeInformationFile` on a disk device (`size` is asked only for the
    /// size classes).
    pub fn disk_volume(
        &self,
        disk: usize,
        class: u32,
        out_size: u32,
        size: impl FnOnce(u8) -> Result<SizeInfo, u32>,
    ) -> Outcome {
        let Some(v) = self
            .disks
            .get(disk)
            .and_then(|d| d.volume)
            .and_then(|v| self.volumes.get(v))
        else {
            return Outcome::status(STATUS_BAD_DEVICE_TYPE);
        };
        if out_size > crate::devproto::MAX_OUT {
            return Outcome::status(STATUS_INVALID_PARAMETER);
        }
        let len = out_size as usize;
        let mut out = vec![0u8; len];
        let mut o = Put(&mut out);
        let (status, info) = match class {
            // FileFsVolumeInformation: no creation time, the serial, no label, objects.
            1 => {
                if len < 24 {
                    (STATUS_INFO_LENGTH_MISMATCH, 0)
                } else {
                    o.u32(8, v.serial);
                    o.u32(12, 0);
                    o.u8(16, 1);
                    (STATUS_SUCCESS, 18)
                }
            }
            // FileFsSizeInformation / FileFsFullSizeInformation.
            3 | 7 => {
                let need = if class == 3 { 24 } else { 32 };
                if len < need {
                    (STATUS_BUFFER_TOO_SMALL, 0)
                } else {
                    match size(v.letter) {
                        Ok(s) => {
                            o.u64(0, s.total_units);
                            if class == 3 {
                                o.u64(8, s.caller_available_units);
                                o.u32(16, s.sectors_per_unit);
                                o.u32(20, s.bytes_per_sector);
                            } else {
                                o.u64(8, s.caller_available_units);
                                o.u64(16, s.actual_available_units);
                                o.u32(24, s.sectors_per_unit);
                                o.u32(28, s.bytes_per_sector);
                            }
                            (STATUS_SUCCESS, need as u32)
                        }
                        Err(st) => (st, 0),
                    }
                }
            }
            // FileFsDeviceInformation. This device also serves opens of the volume's root
            // through its GUID name (`\\?\Volume{...}\`: Wine's ntdll has no DOS-device
            // link for it, so the open lands here), which Windows answers from the file
            // system: FILE_DEVICE_DISK_FILE_SYSTEM, mounted. Wine's mountmgr leaves the class
            // unsupported and GetDriveTypeW then says DRIVE_UNKNOWN, so volume-enumerating
            // apps (Everything) skip C:.
            4 => {
                if len < 8 {
                    (STATUS_INFO_LENGTH_MISMATCH, 0)
                } else {
                    o.u32(0, FILE_DEVICE_DISK_FILE_SYSTEM);
                    o.u32(4, FILE_DEVICE_IS_MOUNTED);
                    (STATUS_SUCCESS, 8)
                }
            }
            // FileFsAttributeInformation: NTFS, as Wine reports a drive with no
            // recognised superblock.
            5 => {
                if len < 16 {
                    (STATUS_INFO_LENGTH_MISMATCH, 0)
                } else {
                    let name = w("NTFS");
                    let n = (name.len() * 2).min(len - 12);
                    o.u32(0, 0x2 | 0x8 | 0x80);
                    o.u32(4, 255);
                    o.u32(8, n as u32);
                    o.utf16(12, &name[..n / 2]);
                    (STATUS_SUCCESS, (12 + n) as u32)
                }
            }
            _ => {
                crate::log::gap_once("harddisk", &format!("volume query {class}"));
                (STATUS_NOT_SUPPORTED, 0)
            }
        };
        if crate::devproto::is_error(status) {
            out.clear();
        } else {
            out.truncate(info as usize);
        }
        Outcome::Done { status, info, out }
    }
}

/// IOCTL_STORAGE_QUERY_PROPERTY on a disk (no serial number: the volumes are directories).
fn query_property(input: &[u8], o: &mut Put) -> (u32, u32) {
    let (Some(id), Some(qtype)) = (input.u32_at(0), input.u32_at(4)) else {
        return (STATUS_INVALID_PARAMETER, 0);
    };
    if input.len() < 12 {
        return (STATUS_INVALID_PARAMETER, 0);
    }
    if qtype == 1 {
        // PropertyExistsQuery: Wine says "not supported" so apps do not rely on it.
        return (STATUS_NOT_SUPPORTED, 0);
    }
    let outlen = o.0.len();
    match id {
        // StorageDeviceProperty: STORAGE_DEVICE_DESCRIPTOR (40 bytes).
        0 => {
            if outlen < 8 {
                (STATUS_INVALID_PARAMETER, 0)
            } else if outlen < 40 {
                o.u32(0, 40);
                o.u32(4, 40);
                (STATUS_SUCCESS, 8)
            } else {
                o.0.fill(0);
                o.u32(0, 40);
                o.u32(4, 40);
                o.u8(8, FILE_DEVICE_DISK as u8);
                o.u32(28, 1); // BusTypeScsi
                (STATUS_SUCCESS, 40)
            }
        }
        // StorageDeviceSeekPenaltyProperty: DEVICE_SEEK_PENALTY_DESCRIPTOR (12 bytes).
        7 => {
            if outlen < 8 {
                (STATUS_INVALID_PARAMETER, 0)
            } else if outlen < 12 {
                o.u32(0, 12);
                o.u32(4, 12);
                (STATUS_SUCCESS, 8)
            } else {
                o.0.fill(0);
                o.u32(0, 12);
                o.u32(4, 12);
                (STATUS_SUCCESS, 12)
            }
        }
        _ => (STATUS_NOT_SUPPORTED, 0),
    }
}

/// IOCTL_MOUNTMGR_QUERY_DHCP_REQUEST_PARAMS: validates the request like Wine and answers
/// every option as absent (no interface in the sandbox is configured by DHCP).
fn dhcp_request_params(input: &[u8], out: &mut [u8]) -> (u32, u32) {
    let Some(count) = input.u32_at(4) else {
        return (STATUS_INVALID_PARAMETER, 0);
    };
    let base = 24u64 + 12 * u64::from(count);
    if base > input.len() as u64 {
        return (STATUS_INVALID_PARAMETER, 0);
    }
    for i in 0..count as usize {
        let e = 24 + 12 * i;
        let (Some(off), Some(size)) = (input.u32_at(e + 4), input.u32_at(e + 8)) else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        if u64::from(off) + u64::from(size) > input.len() as u64 {
            return (STATUS_INVALID_PARAMETER, 0);
        }
    }
    if !input[8..24].contains(&0) {
        return (STATUS_INVALID_PARAMETER, 0);
    }
    let mut o = Put(out);
    if count > 0 && base > o.0.len() as u64 {
        o.u32(0, base as u32);
        return (STATUS_BUFFER_OVERFLOW, 4);
    }
    for i in 0..count as usize {
        let e = 24 + 12 * i;
        o.u32(e + 4, 0);
        o.u32(e + 8, 0);
    }
    (STATUS_SUCCESS, base as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devproto::Outcome;

    fn done(o: Outcome) -> (u32, u32, Vec<u8>) {
        let Outcome::Done { status, info, out } = o;
        (status, info, out)
    }

    fn unix_drive_query(letter: u16) -> Vec<u8> {
        let mut q = vec![0u8; 32];
        Put(&mut q).u16(24, letter);
        q
    }

    #[test]
    fn drives_get_wines_devices_and_identity() {
        let m = MountMgr::new(b"zc");
        assert_eq!(m.disks.len(), 3);
        assert_eq!(m.disks[1].name, w("\\Device\\HarddiskVolume1"));
        assert_eq!(m.disks[2].name, w("\\Device\\HarddiskVolume2"));
        assert_eq!(m.volumes[0].letter, b'c');
        assert_eq!(m.volumes[0].serial, 0x4300_0000);
        let links: Vec<String> = m
            .symlinks()
            .iter()
            .map(|(l, t)| format!("{}->{}", crate::ndr::s(l), crate::ndr::s(t)))
            .collect();
        assert_eq!(
            links,
            [
                "\\??\\MountPointManager->\\Device\\MountPointManager",
                "\\??\\PhysicalDrive0->\\Device\\Harddisk0",
                "\\??\\Volume{00000000-0000-0000-0000-000000000043}->\\Device\\HarddiskVolume1",
                "\\DosDevices\\C:->\\Device\\HarddiskVolume1",
                "\\??\\Volume{00000000-0000-0000-0000-00000000005a}->\\Device\\HarddiskVolume2",
                "\\DosDevices\\Z:->\\Device\\HarddiskVolume2",
            ]
        );
        let f = MountMgr::new(b"a?C");
        assert_eq!(f.disks[1].name, w("\\Device\\Floppy0"));
        assert_eq!(f.volumes[0].drive_type, DRIVE_REMOVABLE);
        assert_eq!(f.volumes.len(), 2);
    }

    #[test]
    fn query_unix_drive_like_wine() {
        let m = MountMgr::new(b"c");
        let q = unix_drive_query(u16::from(b'C'));
        let (st, info, out) = done(m.ioctl(
            IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE,
            IoctlBuf::split(IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE, &q, 512).unwrap(),
        ));
        assert_eq!((st, info, out.len()), (STATUS_SUCCESS, 34, 34));
        assert_eq!(out.u32_at(0), Some(34));
        assert_eq!(out.u32_at(4), Some(DRIVE_FIXED));
        assert_eq!(out.u32_at(12), Some(0x4300_0000));
        assert_eq!(out.u16_at(24), Some(u16::from(b'c')));
        assert_eq!(
            (out.u16_at(26), out.u16_at(28), out.u16_at(30)),
            (Some(0), Some(0), Some(32))
        );
        // ntdll's FileIdInformation asks with a 32-byte output: overflow, header only.
        let (st, info, out) = done(m.ioctl(
            IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE,
            IoctlBuf::split(IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE, &q, 32).unwrap(),
        ));
        assert_eq!((st, info, out.len()), (STATUS_BUFFER_OVERFLOW, 32, 32));
        assert_eq!(out.u16_at(30), Some(0));
        // Unknown drive, by unix device, bad letter, short input.
        for (q, want) in [
            (unix_drive_query(u16::from(b'd')), STATUS_NO_SUCH_DEVICE),
            (unix_drive_query(0), STATUS_NO_SUCH_DEVICE),
            (unix_drive_query(u16::from(b'1')), STATUS_INVALID_PARAMETER),
            (vec![0u8; 31], STATUS_INVALID_PARAMETER),
        ] {
            let (st, _, out) = done(m.ioctl(
                IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE,
                IoctlBuf::split(IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE, &q, 512).unwrap(),
            ));
            assert_eq!((st, out.len()), (want, 0));
        }
    }

    fn points_query(link: Option<&str>, dev: Option<&str>) -> Vec<u8> {
        let mut q = vec![0u8; 24];
        for (s, off, len_off) in [(link, 0usize, 4usize), (dev, 16, 20)] {
            if let Some(s) = s {
                let b: Vec<u8> = w(s).iter().flat_map(|c| c.to_le_bytes()).collect();
                let at = q.len();
                Put(&mut q).u32(off, at as u32);
                Put(&mut q).u16(len_off, b.len() as u16);
                q.extend_from_slice(&b);
            }
        }
        q
    }

    #[test]
    fn query_points_finds_the_volume_name() {
        let m = MountMgr::new(b"c");
        // kernelbase: by device name, wants the \??\Volume{...} link.
        let q = points_query(None, Some("\\device\\harddiskvolume1"));
        let (st, info, out) = done(m.ioctl(
            IOCTL_MOUNTMGR_QUERY_POINTS,
            IoctlBuf::split(IOCTL_MOUNTMGR_QUERY_POINTS, &q, 1024).unwrap(),
        ));
        assert_eq!((st, out.u32_at(4)), (STATUS_SUCCESS, Some(2)));
        assert_eq!(out.u32_at(0), Some(info));
        let (off, len) = (
            out.u32_at(8).unwrap() as usize,
            out.u16_at(12).unwrap() as usize,
        );
        let link: Vec<u16> = out[off..off + len]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        assert_eq!(
            crate::ndr::s(&link),
            "\\??\\Volume{00000000-0000-0000-0000-000000000043}"
        );
        let (doff, dlen) = (
            out.u32_at(24).unwrap() as usize,
            out.u16_at(28).unwrap() as usize,
        );
        assert_eq!(dlen, w("\\Device\\HarddiskVolume1").len() * 2);
        assert!(doff + dlen <= out.len());
        // Too small: the needed size only.
        let (st, info, out) = done(m.ioctl(
            IOCTL_MOUNTMGR_QUERY_POINTS,
            IoctlBuf::split(IOCTL_MOUNTMGR_QUERY_POINTS, &q, 40).unwrap(),
        ));
        assert_eq!((st, info, out.len()), (STATUS_BUFFER_OVERFLOW, 4, 4));
        assert!(out.u32_at(0).unwrap() > 40);
        // By link; no match; hostile offsets.
        let q = points_query(Some("\\DosDevices\\C:"), None);
        let (_, _, out) = done(m.ioctl(
            IOCTL_MOUNTMGR_QUERY_POINTS,
            IoctlBuf::split(IOCTL_MOUNTMGR_QUERY_POINTS, &q, 1024).unwrap(),
        ));
        assert_eq!(out.u32_at(4), Some(1));
        let q = points_query(Some("\\DosDevices\\D:"), None);
        let (st, _, out) = done(m.ioctl(
            IOCTL_MOUNTMGR_QUERY_POINTS,
            IoctlBuf::split(IOCTL_MOUNTMGR_QUERY_POINTS, &q, 1024).unwrap(),
        ));
        assert_eq!((st, out.u32_at(4)), (STATUS_SUCCESS, Some(0)));
        let mut q = points_query(Some("\\DosDevices\\C:"), None);
        Put(&mut q).u32(0, u32::MAX - 2);
        let (st, _, _) = done(m.ioctl(
            IOCTL_MOUNTMGR_QUERY_POINTS,
            IoctlBuf::split(IOCTL_MOUNTMGR_QUERY_POINTS, &q, 1024).unwrap(),
        ));
        assert_eq!(st, STATUS_INVALID_PARAMETER);
        let (st, _, _) = done(m.ioctl(
            IOCTL_MOUNTMGR_QUERY_POINTS,
            IoctlBuf::split(IOCTL_MOUNTMGR_QUERY_POINTS, &q[..10], 1024).unwrap(),
        ));
        assert_eq!(st, STATUS_INVALID_PARAMETER);
    }

    #[test]
    fn dhcp_answers_no_options_and_checks_bounds() {
        let m = MountMgr::new(b"c");
        // Audacity's query: 2 params, 292-byte buffer.
        let mut q = vec![0u8; 292];
        let mut p = Put(&mut q);
        p.u32(4, 2);
        p.bytes(8, b"lo0\0");
        p.u32(24, 1);
        p.u32(28, 77);
        p.u32(36, 3);
        let (st, info, out) = done(m.ioctl(
            IOCTL_MOUNTMGR_QUERY_DHCP_REQUEST_PARAMS,
            IoctlBuf::split(IOCTL_MOUNTMGR_QUERY_DHCP_REQUEST_PARAMS, &q, 292).unwrap(),
        ));
        assert_eq!((st, info), (STATUS_SUCCESS, 48));
        assert_eq!(
            (out.u32_at(24), out.u32_at(28), out.u32_at(32)),
            (Some(1), Some(0), Some(0))
        );
        assert_eq!(out.u32_at(36), Some(3));
        let mut bad = q.clone();
        Put(&mut bad).u32(4, 1000);
        let mut bad2 = q.clone();
        Put(&mut bad2).u32(32, 1000);
        let mut bad3 = q.clone();
        Put(&mut bad3).bytes(8, &[b'x'; 16]);
        for b in [bad, bad2, bad3, q[..30].to_vec()] {
            let (st, _, _) = done(m.ioctl(
                IOCTL_MOUNTMGR_QUERY_DHCP_REQUEST_PARAMS,
                IoctlBuf::split(IOCTL_MOUNTMGR_QUERY_DHCP_REQUEST_PARAMS, &b, 292).unwrap(),
            ));
            assert_eq!(st, STATUS_INVALID_PARAMETER);
        }
    }

    #[test]
    fn credentials_and_definitions_stay_out() {
        let m = MountMgr::new(b"c");
        for (code, want) in [
            (IOCTL_MOUNTMGR_READ_CREDENTIAL, STATUS_NOT_SUPPORTED),
            (IOCTL_MOUNTMGR_ENUMERATE_CREDENTIALS, STATUS_NOT_SUPPORTED),
            (IOCTL_MOUNTMGR_DEFINE_UNIX_DRIVE, STATUS_ACCESS_DENIED),
            (IOCTL_MOUNTMGR_DEFINE_SHELL_FOLDER, STATUS_ACCESS_DENIED),
            (0x6d_0000 | (99 << 2), STATUS_NOT_SUPPORTED),
        ] {
            let (st, _, _) = done(m.ioctl(code, IoctlBuf::split(code, &[0; 64], 64).unwrap()));
            assert_eq!(st, want);
        }
    }

    /// Rufus's GetAutoMount / SetAutoMount (app-v1): 0x6d003c answered (enabled by default),
    /// a set is remembered, bad input and a short output buffer refused.
    #[test]
    fn auto_mount_state_is_answered() {
        assert_eq!(IOCTL_MOUNTMGR_QUERY_AUTO_MOUNT, 0x6d_003c);
        assert_eq!(IOCTL_MOUNTMGR_SET_AUTO_MOUNT, 0x6d_c040);
        // through the service (the shared state: only its shape is checked here, other tests
        // send SET with random input)
        let m = MountMgr::new(b"c");
        let c = IOCTL_MOUNTMGR_QUERY_AUTO_MOUNT;
        let (st, info, out) = done(m.ioctl(c, IoctlBuf::split(c, &[], 4).unwrap()));
        assert_eq!((st, info), (STATUS_SUCCESS, 4));
        assert!(matches!(out.u32_at(0), Some(0 | 1)));
        // the state machine on its own state
        let s = AtomicU32::new(1);
        let mut out = [0u8; 4];
        let q = |s: &AtomicU32, out: &mut [u8]| auto_mount(c, &[], out, s);
        let set =
            |s: &AtomicU32, v: &[u8]| auto_mount(IOCTL_MOUNTMGR_SET_AUTO_MOUNT, v, &mut [], s).0;
        assert_eq!(q(&s, &mut out), (STATUS_SUCCESS, 4));
        assert_eq!(u32::from_le_bytes(out), 1);
        assert_eq!(set(&s, &0u32.to_le_bytes()), STATUS_SUCCESS);
        q(&s, &mut out);
        assert_eq!(u32::from_le_bytes(out), 0);
        assert_eq!(set(&s, &7u32.to_le_bytes()), STATUS_INVALID_PARAMETER);
        assert_eq!(set(&s, &[1]), STATUS_INVALID_PARAMETER);
        assert_eq!(s.load(Ordering::Relaxed), 0);
        assert_eq!(q(&s, &mut [0u8; 2]), (STATUS_INVALID_PARAMETER, 0));
    }

    #[test]
    fn volume_device_answers_getvolumeinformation() {
        let m = MountMgr::new(b"c");
        let nosize = |_: u8| -> Result<SizeInfo, u32> { Err(STATUS_NOT_SUPPORTED) };
        let (st, info, out) = done(m.disk_volume(1, 1, 544, nosize));
        assert_eq!((st, info, out.len()), (STATUS_SUCCESS, 18, 18));
        assert_eq!(out.u32_at(8), Some(0x4300_0000));
        let (st, info, out) = done(m.disk_volume(1, 5, 536, nosize));
        assert_eq!((st, info), (STATUS_SUCCESS, 20));
        assert_eq!(&out[12..20], b"N\0T\0F\0S\0");
        let (st, info, _) = done(m.disk_volume(1, 5, 14, nosize));
        assert_eq!((st, info), (STATUS_INFO_LENGTH_MISMATCH, 0));
        let (st, info, out) = done(m.disk_volume(1, 5, 18, nosize));
        assert_eq!(
            (st, info, &out[12..]),
            (STATUS_SUCCESS, 18, &b"N\0T\0F\0"[..])
        );
        let size = |l: u8| -> Result<SizeInfo, u32> {
            assert_eq!(l, b'c');
            Ok(SizeInfo {
                total_units: 100,
                caller_available_units: 40,
                actual_available_units: 50,
                sectors_per_unit: 8,
                bytes_per_sector: 512,
            })
        };
        let (st, info, out) = done(m.disk_volume(1, 7, 32, size));
        assert_eq!((st, info), (STATUS_SUCCESS, 32));
        assert_eq!((out.u64_at(16), out.u32_at(28)), (Some(50), Some(512)));
        let (st, _, _) = done(m.disk_volume(1, 7, 32, nosize));
        assert_eq!(st, STATUS_NOT_SUPPORTED);
        // Harddisk0 has no volume; unknown disks and classes.
        assert_eq!(
            done(m.disk_volume(0, 1, 544, nosize)).0,
            STATUS_BAD_DEVICE_TYPE
        );
        assert_eq!(
            done(m.disk_volume(9, 1, 544, nosize)).0,
            STATUS_BAD_DEVICE_TYPE
        );
        assert_eq!(
            done(m.disk_volume(1, 2, 544, nosize)).0,
            STATUS_NOT_SUPPORTED
        );
        // FileFsDeviceInformation: FILE_DEVICE_DISK_FILE_SYSTEM, mounted.
        let (st, info, out) = done(m.disk_volume(1, 4, 8, nosize));
        assert_eq!((st, info), (STATUS_SUCCESS, 8));
        assert_eq!((out.u32_at(0), out.u32_at(4)), (Some(8), Some(0x20)));
        assert_eq!(
            done(m.disk_volume(1, 4, 7, nosize)).0,
            STATUS_INFO_LENGTH_MISMATCH
        );
        assert_eq!(fsctl_name(0x9_00f4), Some("FSCTL_QUERY_USN_JOURNAL"));
        assert_eq!(fsctl_name(0x2d_1400), None);
        assert_eq!(
            done(m.disk_volume(1, 1, u32::MAX, nosize)).0,
            STATUS_INVALID_PARAMETER
        );
    }

    #[test]
    fn disk_ioctls() {
        let m = MountMgr::new(b"c");
        let call = |code: u32, input: &[u8], out: u32| {
            done(m.disk_ioctl(1, code, IoctlBuf::split(code, input, out).unwrap(), None))
        };
        // Steam-style query: device descriptor header first, then the full one.
        let q = [0u8; 12];
        assert_eq!(call(IOCTL_STORAGE_QUERY_PROPERTY, &q, 12).1, 8);
        let (st, info, out) = call(IOCTL_STORAGE_QUERY_PROPERTY, &q, 40);
        assert_eq!((st, info, out.u32_at(28)), (STATUS_SUCCESS, 40, Some(1)));
        let mut q7 = [0u8; 12];
        q7[0] = 7;
        assert_eq!(call(IOCTL_STORAGE_QUERY_PROPERTY, &q7, 12).1, 12);
        let mut exists = [0u8; 12];
        exists[4] = 1;
        assert_eq!(
            call(IOCTL_STORAGE_QUERY_PROPERTY, &exists, 40).0,
            STATUS_NOT_SUPPORTED
        );
        assert_eq!(
            call(IOCTL_STORAGE_QUERY_PROPERTY, &q[..8], 40).0,
            STATUS_INVALID_PARAMETER
        );
        let (_, info, out) = call(IOCTL_STORAGE_GET_DEVICE_NUMBER, &[], 12);
        assert_eq!((info, out.u32_at(8)), (12, Some(1)));
        assert_eq!(call(IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], 64).1, 40);
        assert_eq!(call(IOCTL_DISK_GET_DRIVE_GEOMETRY, &[], 10).1, 10);
        assert_eq!(
            call(IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], 16).0,
            STATUS_INVALID_PARAMETER
        );
        assert_eq!(call(IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], 32).1, 32);
        assert_eq!(
            call(IOCTL_CDROM_READ_TOC, &[], 32).0,
            STATUS_INVALID_DEVICE_REQUEST
        );
    }
}
