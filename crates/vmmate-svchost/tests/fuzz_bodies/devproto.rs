// The devproto fuzz body: the driver host as wineserver drives it. The input is a sequence of
// IRPs: 32 bytes of `union irp_params` (devproto::Call::parse on the raw bytes), the
// request's input data and a byte of routing hints. Small device, file and IRP pointers and
// small IOCTL codes are mapped to the ones the host handed out and the codes its devices
// serve, so requests reach mountmgr, the disks, nsi (tables, ICMP echo, change
// notifications) and the raw-input devices; large values go through unchanged. The first
// byte picks the network view (sandbox, virtual adapter, with server TCP/UDP rows) and the
// drive letters. Checked: no panic; a completed request never returns more than the
// client's output size; only IRPs the host reported pending are ever completed, each once;
// pending echoes complete within their IRP's output size; icmp::echo with an arbitrary
// output length never returns more than it. Returns how many requests were answered.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use vmmate_svchost::devices::{Action, DevHost};
use vmmate_svchost::devproto::{
    Call, IRP_PARAMS_SIZE, METHOD_BUFFERED, Outcome, ioctl_method, is_error,
};
use vmmate_svchost::mountmgr::{self, MountMgr, SizeInfo};
use vmmate_svchost::nsi::{self, NetView, Nsi, TCP_CONN_SIZE, UDP_ENDPOINT_SIZE};

const CODES: &[u32] = &[
    mountmgr::IOCTL_MOUNTMGR_QUERY_POINTS,
    mountmgr::IOCTL_MOUNTMGR_QUERY_AUTO_MOUNT,
    mountmgr::IOCTL_MOUNTMGR_SET_AUTO_MOUNT,
    mountmgr::IOCTL_MOUNTMGR_DEFINE_UNIX_DRIVE,
    mountmgr::IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE,
    mountmgr::IOCTL_MOUNTMGR_DEFINE_SHELL_FOLDER,
    mountmgr::IOCTL_MOUNTMGR_QUERY_SHELL_FOLDER,
    mountmgr::IOCTL_MOUNTMGR_READ_CREDENTIAL,
    mountmgr::IOCTL_MOUNTMGR_WRITE_CREDENTIAL,
    mountmgr::IOCTL_MOUNTMGR_DELETE_CREDENTIAL,
    mountmgr::IOCTL_MOUNTMGR_ENUMERATE_CREDENTIALS,
    mountmgr::IOCTL_MOUNTMGR_QUERY_DHCP_REQUEST_PARAMS,
    mountmgr::IOCTL_MOUNTMGR_QUERY_SYMBOL_FILE,
    mountmgr::IOCTL_DISK_GET_DRIVE_GEOMETRY,
    mountmgr::IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
    mountmgr::IOCTL_STORAGE_GET_DEVICE_NUMBER,
    mountmgr::IOCTL_STORAGE_QUERY_PROPERTY,
    mountmgr::IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
    mountmgr::IOCTL_CDROM_READ_TOC,
    nsi::IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
    nsi::IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
    nsi::IOCTL_NSIPROXY_WINE_GET_PARAMETER,
    nsi::IOCTL_NSIPROXY_WINE_ICMP_ECHO,
    nsi::IOCTL_NSIPROXY_WINE_CHANGE_NOTIFICATION,
    vmmate_svchost::hid::IOCTL_HID_GET_WINE_RAWINPUT_HANDLE,
    vmmate_svchost::hid::IOCTL_HID_GET_MANUFACTURER_STRING,
    vmmate_svchost::hid::IOCTL_HID_GET_PRODUCT_STRING,
    vmmate_svchost::hid::IOCTL_HID_GET_SERIALNUMBER_STRING,
];

fn udp_rows() -> Vec<[u8; UDP_ENDPOINT_SIZE]> {
    let mut r = [0u8; UDP_ENDPOINT_SIZE];
    r[0] = 2;
    r[2..4].copy_from_slice(&53u16.to_be_bytes());
    r[4..8].copy_from_slice(&[127, 0, 0, 1]);
    vec![r; 3]
}

fn tcp_rows(_state: u32) -> Vec<[u8; TCP_CONN_SIZE]> {
    let mut r = [0u8; TCP_CONN_SIZE];
    r[0] = 2;
    r[4..8].copy_from_slice(&[127, 0, 0, 1]);
    vec![r; 2]
}

fn sizes(letter: u8) -> Result<SizeInfo, u32> {
    if letter.is_multiple_of(2) {
        Ok(SizeInfo {
            total_units: u64::MAX / 3,
            caller_available_units: 1 << 40,
            actual_available_units: 1 << 41,
            sectors_per_unit: 8,
            bytes_per_sector: 512,
        })
    } else {
        Err(0xC000_00BB)
    }
}

fn out_size(call: &Call) -> Option<u32> {
    match *call {
        Call::Read { out_size, .. }
        | Call::Ioctl { out_size, .. }
        | Call::Volume { out_size, .. } => Some(out_size),
        _ => None,
    }
}

pub fn run(data: &[u8]) -> usize {
    let mut src = Src::new(data);
    let cfg = src.u8();
    let mut view = NetView::sandbox(u64::from(src.u32()) << 24);
    if cfg & 1 != 0 {
        view = view.with_virtual_adapter();
    }
    if cfg & 2 != 0 {
        view.udp = Some(udp_rows);
        view.tcp = Some(tcp_rows);
    }
    let letters: &[u8] = match cfg >> 2 & 3 {
        0 => b"c",
        1 => b"cdz",
        2 => b"",
        _ => b"abcdefghijklmnopqrstuvwxyz",
    };
    let mut host = DevHost::new(MountMgr::new(letters), Nsi::new(view), cfg & 16 == 0);
    let mut files: Vec<u64> = Vec::new();
    // IRP pointer reported pending -> (its server handle, its output size)
    let mut pending: BTreeMap<u64, (u32, u32)> = BTreeMap::new();
    let mut irp = 0u32;
    let mut answered = 0;
    let t0 = Instant::now();
    while !src.done() {
        let params = src.take(IRP_PARAMS_SIZE);
        let len = usize::from(src.u16() % 4096);
        let input = src.take(len);
        let hint = src.u8();
        let Some(mut call) = Call::parse(params) else {
            continue;
        };
        let remap_file = |f: &mut u64| {
            if *f < 256 && !files.is_empty() {
                *f = files[*f as usize % files.len()];
            }
        };
        match &mut call {
            Call::Create { device, .. } => {
                if *device < 256 {
                    *device = DevHost::device_ptr(*device as usize % host.devices.len());
                }
            }
            Call::Close { file }
            | Call::Read { file, .. }
            | Call::Write { file }
            | Call::Flush { file }
            | Call::Volume { file, .. }
            | Call::Free { obj: file } => remap_file(file),
            Call::Ioctl { file, code, .. } => {
                remap_file(file);
                if *code < 256 {
                    *code = CODES[*code as usize % CODES.len()];
                }
            }
            Call::Cancel { irp } => {
                if *irp < 256 && !pending.is_empty() {
                    *irp = *pending.keys().nth(*irp as usize % pending.len()).unwrap();
                }
            }
        }
        irp = irp.wrapping_add(4);
        let size = out_size(&call);
        match host.dispatch(call, input, irp, &mut sizes) {
            Action::Reply(Outcome::Done { status, info, out }) => {
                answered += 1;
                let max = size.unwrap_or(0) as usize;
                assert!(
                    out.len() <= max,
                    "{call:?}: {} bytes out, {max} asked",
                    out.len()
                );
                // IoStatus.Information reaches the client as the bytes written: never more
                // than the system buffer (max(input, output) for buffered IOCTLs, as Wine's
                // ntoskrnl allocates it; Wine's mountmgr reports its 32-byte header even for
                // a shorter output), the output buffer otherwise
                let sysbuf = match call {
                    Call::Ioctl { code, .. } if ioctl_method(code) == METHOD_BUFFERED => {
                        max.max(input.len())
                    }
                    _ => max,
                };
                assert!(
                    is_error(status) || info as usize <= sysbuf,
                    "{call:?}: status {status:#x} with Information {info} for {max} bytes"
                );
            }
            Action::Open { ptr } => {
                answered += 1;
                if files.len() < 256 {
                    files.push(ptr);
                }
            }
            Action::Pend { token } => {
                answered += 1;
                let size = size.expect("only IOCTLs pend");
                assert!(pending.insert(token, (irp, size)).is_none(), "token reused");
                // the model keeps a dropped IRP: an echo stays due after a drop
                if hint & 1 != 0 {
                    host.drop_pending(token);
                }
            }
            Action::Complete { handles } => {
                answered += 1;
                for h in handles {
                    let t = pending.iter().find(|(_, (x, _))| *x == h).map(|(t, _)| *t);
                    let t = t.unwrap_or_else(|| panic!("completed IRP {h:#x} was never pending"));
                    pending.remove(&t);
                }
            }
        }
        if hint & 4 != 0 {
            let later = t0 + Duration::from_secs(u64::from(hint >> 3) * 3600);
            let _ = host.next_echo_in(later);
            for (h, Outcome::Done { out, .. }) in host.due_echoes(later) {
                let t = pending.iter().find(|(_, (x, _))| *x == h).map(|(t, _)| *t);
                let t = t.unwrap_or_else(|| panic!("echo for IRP {h:#x} that was never pending"));
                let (_, max) = pending.remove(&t).unwrap();
                assert!(
                    out.len() <= max as usize,
                    "echo of {} bytes for {max}",
                    out.len()
                );
            }
        }
        if hint & 8 != 0 {
            let out_len =
                (u32::from_le_bytes(params[4..8].try_into().unwrap()) >> (hint >> 4)) as usize;
            let e = host.nsi.icmp_echo(input, out_len);
            let (vmmate_svchost::icmp::Echo::Now(Outcome::Done { out, .. })
            | vmmate_svchost::icmp::Echo::Later {
                result: Outcome::Done { out, .. },
                ..
            }) = e;
            assert!(
                out.len() <= out_len,
                "echo of {} bytes for {out_len}",
                out.len()
            );
            let _ = Nsi::notification_ok(input);
        }
    }
    answered
}

#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
fn irp(out: &mut Vec<u8>, words: &[(usize, u64, usize)], input: &[u8], hint: u8) {
    let mut p = [0u8; IRP_PARAMS_SIZE];
    for &(off, v, n) in words {
        p[off..off + n].copy_from_slice(&v.to_le_bytes()[..n]);
    }
    out.extend_from_slice(&p);
    out.extend_from_slice(&(input.len() as u16).to_le_bytes());
    out.extend_from_slice(input);
    out.push(hint);
}

/// An IOCTL on the n-th opened file (the body maps file 0..255 to the files it opened).
#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
fn ioctl(out: &mut Vec<u8>, file: u64, code: u32, out_size: u32, input: &[u8], hint: u8) {
    use vmmate_svchost::devproto::IRP_CALL_IOCTL;
    irp(
        out,
        &[
            (0, IRP_CALL_IOCTL.into(), 4),
            (4, code.into(), 4),
            (8, out_size.into(), 4),
            (16, file, 8),
        ],
        input,
        hint,
    );
}

#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
fn module_id(n: u32) -> [u8; 24] {
    let mut m = [0u8; 24];
    m[..2].copy_from_slice(&24u16.to_le_bytes());
    m[4..8].copy_from_slice(&1u32.to_le_bytes());
    m[8..12].copy_from_slice(&(0xeb00_4a00 + n).to_le_bytes());
    m[12..].copy_from_slice(&[
        0x1a, 0x9b, 0xd4, 0x11, 0x91, 0x23, 0x00, 0x50, 0x04, 0x77, 0x59, 0xbc,
    ]);
    m
}

/// Seeds: open every device, then the requests Wine's clients send: mount points and unix
/// drives, disk geometry and properties, volume information, every NSI table enumerated,
/// get-all and get-parameter by key, loopback and remote ICMP echoes, change notifications
/// cancelled and freed, raw-input handles and strings.
#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
pub fn seeds() -> Vec<Vec<u8>> {
    use vmmate_svchost::devproto::{
        IRP_CALL_CANCEL, IRP_CALL_CREATE, IRP_CALL_FREE, IRP_CALL_VOLUME,
    };
    // nsiproxy's tables: (module, table, key size, record sizes)
    const TABLES: &[(u32, u32, [u32; 4])] = &[
        (0x11, 0, [8, 1092, 216, 600]),
        (0, 7, [8, 240, 88, 32]),
        (0, 10, [16, 28, 8, 8]),
        (0, 16, [48, 32, 20, 8]),
        (1, 10, [24, 28, 8, 8]),
        (3, 3, [56, 0, 24, 32]),
        (2, 1, [28, 0, 0, 32]),
    ];
    let open_all = |s: &mut Vec<u8>| {
        for d in 0..8u64 {
            irp(
                s,
                &[(0, IRP_CALL_CREATE.into(), 4), (16, d, 8), (24, 0x40, 4)],
                &[],
                0,
            );
        }
    };
    let mut out = Vec::new();
    for cfg in [0u8, 1 | 2 | 4, 2 | 8, 12 | 16] {
        let mut s = vec![cfg, 0, 0, 0xdc, 0x01];
        open_all(&mut s);
        // mountmgr (file 0): points, unix drive, auto mount, dhcp
        let mut q = vec![0u8; 24];
        let dev: Vec<u8> = "\\Device\\HarddiskVolume1"
            .encode_utf16()
            .flat_map(|c| c.to_le_bytes())
            .collect();
        q[16..20].copy_from_slice(&24u32.to_le_bytes());
        q[20..22].copy_from_slice(&(dev.len() as u16).to_le_bytes());
        q.extend_from_slice(&dev);
        ioctl(
            &mut s,
            0,
            mountmgr::IOCTL_MOUNTMGR_QUERY_POINTS,
            4096,
            &q,
            0,
        );
        let mut q = vec![0u8; 32];
        q[24..26].copy_from_slice(&u16::from(b'c').to_le_bytes());
        ioctl(
            &mut s,
            0,
            mountmgr::IOCTL_MOUNTMGR_QUERY_UNIX_DRIVE,
            1024,
            &q,
            0,
        );
        ioctl(
            &mut s,
            0,
            mountmgr::IOCTL_MOUNTMGR_QUERY_AUTO_MOUNT,
            4,
            &[],
            0,
        );
        ioctl(
            &mut s,
            0,
            mountmgr::IOCTL_MOUNTMGR_QUERY_DHCP_REQUEST_PARAMS,
            64,
            &[0; 64],
            0,
        );
        // disks (files 2..): geometry, property, extents, number; volume information
        for f in 2..4u64 {
            for code in [
                mountmgr::IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
                mountmgr::IOCTL_STORAGE_QUERY_PROPERTY,
                mountmgr::IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
                mountmgr::IOCTL_STORAGE_GET_DEVICE_NUMBER,
            ] {
                ioctl(&mut s, f, code, 512, &[0; 12], 0);
            }
            for class in [1u64, 3, 4, 5, 7] {
                irp(
                    &mut s,
                    &[
                        (0, IRP_CALL_VOLUME.into(), 4),
                        (4, class, 4),
                        (8, 1024, 4),
                        (16, f, 8),
                    ],
                    &[],
                    0,
                );
            }
        }
        // nsi (file 1): enumerate (count, then records), get all by a zero key, a parameter
        for &(m, t, sz) in TABLES {
            for (sizes, count) in [([0u32; 4], 0u32), (sz, 4)] {
                let mut q = vec![0u8; 56];
                q[..24].copy_from_slice(&module_id(m));
                q[24..28].copy_from_slice(&1u32.to_le_bytes());
                q[32..36].copy_from_slice(&t.to_le_bytes());
                for (i, v) in sizes.iter().enumerate() {
                    q[36 + 4 * i..40 + 4 * i].copy_from_slice(&v.to_le_bytes());
                }
                q[52..56].copy_from_slice(&count.to_le_bytes());
                let total = 4 + sz.iter().sum::<u32>() * 4;
                ioctl(
                    &mut s,
                    1,
                    nsi::IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
                    total,
                    &q,
                    0,
                );
            }
            let mut q = vec![0u8; 48];
            q[..24].copy_from_slice(&module_id(m));
            q[28..32].copy_from_slice(&t.to_le_bytes());
            q[32..36].copy_from_slice(&sz[0].to_le_bytes());
            for i in 0..3 {
                q[36 + 4 * i..40 + 4 * i].copy_from_slice(&sz[i + 1].to_le_bytes());
            }
            q.extend(std::iter::repeat_n(0, sz[0] as usize));
            q[48..52.min(48 + sz[0] as usize)]
                .copy_from_slice(&[1, 0, 0, 0][..4.min(sz[0] as usize)]);
            ioctl(
                &mut s,
                1,
                nsi::IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
                sz[1] + sz[2] + sz[3],
                &q,
                0,
            );
            let mut q = vec![0u8; 44];
            q[..24].copy_from_slice(&module_id(m));
            q[28..32].copy_from_slice(&t.to_le_bytes());
            q[32..36].copy_from_slice(&sz[0].to_le_bytes());
            q[36..40].copy_from_slice(&1u32.to_le_bytes());
            q.extend(std::iter::repeat_n(0, sz[0] as usize));
            ioctl(&mut s, 1, nsi::IOCTL_NSIPROXY_WINE_GET_PARAMETER, 4, &q, 0);
        }
        // ICMP echoes: loopback (now), a remote host (after its timeout); a change
        // notification, cancelled; another, freed with its file
        for (dst, timeout) in [([127u8, 0, 0, 1], 10u32), ([8, 8, 8, 8], 2000)] {
            let mut q = vec![0u8; 84 + 32];
            q[0..2].copy_from_slice(&2u16.to_le_bytes());
            q[28..30].copy_from_slice(&2u16.to_le_bytes());
            q[32..36].copy_from_slice(&dst);
            q[56..64].copy_from_slice(&0x1000u64.to_le_bytes());
            q[64] = 64;
            q[72..76].copy_from_slice(&32u32.to_le_bytes());
            q[76..80].copy_from_slice(&timeout.to_le_bytes());
            q[80..84].copy_from_slice(&128u32.to_le_bytes());
            ioctl(
                &mut s,
                1,
                nsi::IOCTL_NSIPROXY_WINE_ICMP_ECHO,
                40 + 32,
                &q,
                4 | 8 | 0x10,
            );
        }
        let mut q = vec![0u8; 48];
        q[..24].copy_from_slice(&module_id(0));
        ioctl(
            &mut s,
            1,
            nsi::IOCTL_NSIPROXY_WINE_CHANGE_NOTIFICATION,
            0,
            &q,
            0,
        );
        irp(&mut s, &[(0, IRP_CALL_CANCEL.into(), 4), (8, 0, 8)], &[], 0);
        ioctl(
            &mut s,
            1,
            nsi::IOCTL_NSIPROXY_WINE_CHANGE_NOTIFICATION,
            0,
            &q,
            0,
        );
        irp(&mut s, &[(0, IRP_CALL_FREE.into(), 4), (8, 1, 8)], &[], 0);
        // raw input (files 4 and 5 when the HID devices exist)
        for f in [4u64, 5] {
            ioctl(
                &mut s,
                f,
                vmmate_svchost::hid::IOCTL_HID_GET_WINE_RAWINPUT_HANDLE,
                4,
                &[],
                0,
            );
            ioctl(
                &mut s,
                f,
                vmmate_svchost::hid::IOCTL_HID_GET_PRODUCT_STRING,
                64,
                &[0; 64],
                0,
            );
        }
        out.push(s);
    }
    out
}
