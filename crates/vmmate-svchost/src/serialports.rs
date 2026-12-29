// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/mountmgr.sys/device.c
//   Copyright 2006 Alexandre Julliard
//! Serial ports, as Wine's mountmgr publishes them (dlls/mountmgr.sys/device.c,
//! `create_port_devices`), for the `rust` services profile.
//!
//! The controller attaches devices per environment (crates/vmmate/src/serial.rs) and
//! writes them, offline, as `HKLM\Software\Wine\Ports` `"COMn"="/dev/cu.*"` plus the
//! `dosdevices/comN` links that `CreateFile("\\.\COMn")` opens. What is left for the driver
//! host each session is the volatile part Wine's mountmgr makes from that key:
//! - `HKLM\HARDWARE\DEVICEMAP\SERIALCOMM` `"\Device\Serial<n-1>"="COMn"` (what .NET's
//!   `SerialPort.GetPortNames` and most Delphi/VB port lists read);
//! - the object link `\??\COMn` -> `\Device\Serial<n-1>` (`QueryDosDevice("COMn")`, and
//!   `QueryDosDevice(NULL)` lists it), plus `\??\AUX` -> `\??\COM1` for port 1.
//!
//! No `\Device\SerialN` device object is created: Wine's has no request handlers either
//! (I/O goes through the dosdevices link to the tty, served by ntdll's serial.c), and no
//! device node is opened here. Unlike Wine's driver, no host ports are auto-detected
//! (Wine's mac build detects none either): only what the controller attached.

use crate::config::{REG_SZ, Value};

/// Wine's limit (`MAX_PORTS`).
pub const MAX_PORTS: u32 = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    /// COM number, 1..=MAX_PORTS.
    pub n: u32,
    /// Unix node (informational: the I/O path is the dosdevices link).
    pub path: String,
}

fn utf16_to_string(data: &[u8]) -> Option<String> {
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16(&units).ok()
}

/// The ports in `HKLM\Software\Wine\Ports`' values: `COMn` (any case) of type REG_SZ with
/// an absolute `/dev/` path; anything else (LPT, malformed, duplicates) is skipped. Sorted.
pub fn ports(values: &[(Vec<u16>, Value)]) -> Vec<Port> {
    let mut out: Vec<Port> = Vec::new();
    for (name, (ty, data)) in values {
        if *ty != REG_SZ {
            continue;
        }
        let Ok(name) = String::from_utf16(name) else {
            continue;
        };
        let Some(num) = name
            .get(..3)
            .filter(|p| p.eq_ignore_ascii_case("com"))
            .and_then(|_| name.get(3..))
        else {
            continue;
        };
        if num.is_empty() || num.len() > 3 || !num.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(n) = num.parse::<u32>() else { continue };
        if !(1..=MAX_PORTS).contains(&n) || out.iter().any(|p| p.n == n) {
            continue;
        }
        let Some(path) = utf16_to_string(data) else {
            continue;
        };
        if !path.starts_with("/dev/") || path.len() > 255 {
            continue;
        }
        out.push(Port { n, path });
    }
    out.sort_by_key(|p| p.n);
    out
}

/// NT device name Wine's mountmgr gives COMn.
pub fn device_name(n: u32) -> String {
    format!("\\Device\\Serial{}", n - 1)
}

/// Object links: (link, target).
pub fn links(ports: &[Port]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for p in ports {
        out.push((format!("\\??\\COM{}", p.n), device_name(p.n)));
        if p.n == 1 {
            out.push(("\\??\\AUX".into(), "\\??\\COM1".into()));
        }
    }
    out
}

/// SERIALCOMM values: (name, data).
pub fn serialcomm(ports: &[Port]) -> Vec<(String, String)> {
    ports
        .iter()
        .map(|p| (device_name(p.n), format!("COM{}", p.n)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(name: &str, ty: u32, s: &str) -> (Vec<u16>, Value) {
        let mut data: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        data.extend([0, 0]);
        (name.encode_utf16().collect(), (ty, data))
    }

    #[test]
    fn ports_come_from_com_values_only() {
        let vals = [
            v("COM7", REG_SZ, "/dev/ttys012"),
            v("com3", REG_SZ, "/dev/cu.usbserial-A10KXYZA"),
            v("LPT1", REG_SZ, "/dev/lp0"),
            v("COM4", 4, "/dev/cu.x"),
            v("COM0", REG_SZ, "/dev/cu.x"),
            v("COM257", REG_SZ, "/dev/cu.x"),
            v("COMx", REG_SZ, "/dev/cu.x"),
            v("COM5", REG_SZ, "relative"),
            v("COM3", REG_SZ, "/dev/cu.dup"),
            v("COM", REG_SZ, "/dev/cu.x"),
        ];
        let p = ports(&vals);
        assert_eq!(
            p,
            vec![
                Port {
                    n: 3,
                    path: "/dev/cu.usbserial-A10KXYZA".into()
                },
                Port {
                    n: 7,
                    path: "/dev/ttys012".into()
                },
            ]
        );
        assert_eq!(
            links(&p),
            vec![
                ("\\??\\COM3".to_string(), "\\Device\\Serial2".to_string()),
                ("\\??\\COM7".to_string(), "\\Device\\Serial6".to_string()),
            ]
        );
        assert_eq!(
            serialcomm(&p),
            vec![
                ("\\Device\\Serial2".to_string(), "COM3".to_string()),
                ("\\Device\\Serial6".to_string(), "COM7".to_string()),
            ]
        );
    }

    #[test]
    fn com1_also_gets_aux() {
        let p = ports(&[v("COM1", REG_SZ, "/dev/cu.a")]);
        assert_eq!(
            links(&p)[1],
            ("\\??\\AUX".to_string(), "\\??\\COM1".to_string())
        );
    }

    #[test]
    fn no_ports_no_links() {
        assert!(ports(&[]).is_empty());
        assert!(links(&[]).is_empty() && serialcomm(&[]).is_empty());
    }
}
