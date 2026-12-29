// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - include/wine/hid.h
//   Copyright 2015 Aric Stewart
// - dlls/winebus.sys/unixlib.c
//   Copyright 2021 Rémi Bernon for CodeWeavers
// - dlls/hidclass.sys/device.c
//   Copyright (C) 2015 Aric Stewart
//! The virtual raw-input mouse and keyboard, in place of Wine's winebus.sys + winehid.sys
//! + hidclass.sys for environments without gamepads.
//!
//! What uses them (Wine 11 `dlls/win32u/rawinput.c`; suite trace: SDL games such as
//! Luanti call GetRawInputDeviceList + GetRawInputDeviceInfo at start): win32u builds the
//! raw-input device list from the registry's mouse / keyboard / HID device-interface keys
//! (`Control\DeviceClasses\{378de44c...}` etc., in the base's registry since prefix
//! creation), opens each interface's symbolic link and asks
//! `IOCTL_HID_GET_WINE_RAWINPUT_HANDLE`. Wine's virtual devices answer 1 (mouse) and 2
//! (keyboard), the handles wineserver puts in every WM_INPUT it generates from the
//! display driver's mouse and keyboard input. So two tiny devices behind the existing
//! interface links reproduce Wine's list exactly; WM_INPUT itself never involved HID.
//!
//! Not served: HID reports (Wine's virtual mouse/keyboard send none either; input comes
//! from the display driver), the HID-class interfaces of these devices (the same
//! handles, ignored by win32u as duplicates), and physical gamepads: those need Wine's
//! winebus (IOHID on macOS), kept by the `rust-gamepads` services profile.

use crate::devproto::{
    IoctlBuf, Outcome, Put, STATUS_BUFFER_TOO_SMALL, STATUS_NOT_SUPPORTED, STATUS_SUCCESS,
};

/// `IOCTL_HID_GET_WINE_RAWINPUT_HANDLE` (HID_BUFFER_CTL_CODE(300)).
pub const IOCTL_HID_GET_WINE_RAWINPUT_HANDLE: u32 = (0x0b << 16) | (300 << 2);

/// (raw-input handle, device name). The handles are wineserver's WINE_MOUSE_HANDLE and
/// WINE_KEYBOARD_HANDLE.
pub const DEVICES: &[(u32, &str)] = &[
    (1, "\\Device\\vmmate-rawinput-mouse"),
    (2, "\\Device\\vmmate-rawinput-keyboard"),
];

/// The interface classes whose links point at the devices: mouse and keyboard
/// (GUID_DEVINTERFACE_MOUSE / _KEYBOARD), with the hardware ids of Wine's virtual devices.
pub const INTERFACES: &[(u32, &str, &str)] = &[
    (
        1,
        "{378DE44C-56EF-11D1-BC8C-00A0C91405DD}",
        "HID#VID_845E&PID_0001#",
    ),
    (
        2,
        "{884B96C3-56EF-11D1-BC8C-00A0C91405DD}",
        "HID#VID_845E&PID_0002#",
    ),
];

/// HidD_GetManufacturerString / GetProductString / GetSerialNumberString
/// (`HID_OUT_CTL_CODE(110..112)`): SDL3 names raw-input devices with them (vkQuake asks
/// at start).
pub const IOCTL_HID_GET_MANUFACTURER_STRING: u32 = (0x0b << 16) | (110 << 2) | 2;
pub const IOCTL_HID_GET_PRODUCT_STRING: u32 = (0x0b << 16) | (111 << 2) | 2;
pub const IOCTL_HID_GET_SERIALNUMBER_STRING: u32 = (0x0b << 16) | (112 << 2) | 2;

/// The strings of Wine's virtual devices (winebus `mouse_device_desc` /
/// `keyboard_device_desc`), so apps see the same names as on Wine.
fn device_string(handle: u32, code: u32) -> Option<&'static str> {
    Some(match code {
        IOCTL_HID_GET_MANUFACTURER_STRING => "The Wine Project",
        IOCTL_HID_GET_PRODUCT_STRING if handle == 1 => "Wine HID mouse",
        IOCTL_HID_GET_PRODUCT_STRING => "Wine HID keyboard",
        IOCTL_HID_GET_SERIALNUMBER_STRING => "0000",
        _ => return None,
    })
}

pub fn ioctl(handle: u32, code: u32, mut b: IoctlBuf) -> Outcome {
    let (status, info) = match code {
        IOCTL_HID_GET_WINE_RAWINPUT_HANDLE => {
            if b.out.len() < 4 {
                (STATUS_BUFFER_TOO_SMALL, 0)
            } else {
                Put(&mut b.out).u32(0, handle);
                (STATUS_SUCCESS, 4)
            }
        }
        _ => match device_string(handle, code) {
            // NUL-terminated UTF-16, as hidclass copies it; too small a buffer fails
            // (no truncation), like hidclass.
            Some(s) => {
                let mut w: Vec<u16> = s.encode_utf16().collect();
                w.push(0);
                let n = w.len() * 2;
                if b.out.len() < n {
                    (STATUS_BUFFER_TOO_SMALL, 0)
                } else {
                    Put(&mut b.out).utf16(0, &w);
                    (STATUS_SUCCESS, n as u32)
                }
            }
            None => (STATUS_NOT_SUPPORTED, 0),
        },
    };
    b.finish(status, info)
}

/// The object-manager link for an interface's registry `SymbolicLink` value
/// (`\\?\HID#VID_845E&PID_0001#...#{guid}` -> `\??\HID#...`), if it is one of the
/// virtual devices' links and well formed: (raw-input handle, link).
pub fn link_for(value: &[u16]) -> Option<(u32, Vec<u16>)> {
    let s = String::from_utf16(value).ok()?;
    let rest = s.strip_prefix("\\\\?\\")?;
    if rest.len() > 200 || rest.contains(['\\', '/', '\0']) {
        return None;
    }
    let upper = rest.to_ascii_uppercase();
    let &(h, _, _) = INTERFACES
        .iter()
        .find(|(_, guid, hwid)| upper.starts_with(hwid) && upper.ends_with(guid))?;
    Some((h, crate::ndr::w(&format!("\\??\\{rest}"))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ndr::w;

    #[test]
    fn rawinput_handle_ioctl() {
        let b = IoctlBuf::split(IOCTL_HID_GET_WINE_RAWINPUT_HANDLE, &[], 4).unwrap();
        assert_eq!(
            ioctl(2, IOCTL_HID_GET_WINE_RAWINPUT_HANDLE, b),
            Outcome::Done {
                status: STATUS_SUCCESS,
                info: 4,
                out: vec![2, 0, 0, 0]
            }
        );
        let b = IoctlBuf::split(IOCTL_HID_GET_WINE_RAWINPUT_HANDLE, &[], 2).unwrap();
        assert_eq!(
            ioctl(2, IOCTL_HID_GET_WINE_RAWINPUT_HANDLE, b),
            Outcome::Done {
                status: STATUS_BUFFER_TOO_SMALL,
                info: 0,
                out: vec![]
            }
        );
        let code = (0x0b << 16) | (106 << 2);
        let b = IoctlBuf::split(code, &[], 12).unwrap();
        assert!(matches!(
            ioctl(1, code, b),
            Outcome::Done {
                status: STATUS_NOT_SUPPORTED,
                ..
            }
        ));
        assert_eq!(IOCTL_HID_GET_WINE_RAWINPUT_HANDLE, 722_096);
    }

    #[test]
    fn device_strings_like_wines_virtual_devices() {
        assert_eq!(IOCTL_HID_GET_MANUFACTURER_STRING, 0xb_01ba);
        // METHOD_OUT_DIRECT: the output buffer travels at the end of the data.
        let b = IoctlBuf::split(IOCTL_HID_GET_PRODUCT_STRING, &[0; 256], 256).unwrap();
        let Outcome::Done { status, info, out } = ioctl(1, IOCTL_HID_GET_PRODUCT_STRING, b);
        assert_eq!((status, info), (STATUS_SUCCESS, 30));
        let s: Vec<u16> = out[..28]
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&s).unwrap(), "Wine HID mouse");
        assert_eq!(&out[28..30], &[0, 0]);
        let b = IoctlBuf::split(IOCTL_HID_GET_MANUFACTURER_STRING, &[0; 8], 8).unwrap();
        assert!(matches!(
            ioctl(2, IOCTL_HID_GET_MANUFACTURER_STRING, b),
            Outcome::Done {
                status: STATUS_BUFFER_TOO_SMALL,
                info: 0,
                ..
            }
        ));
        let b = IoctlBuf::split(IOCTL_HID_GET_SERIALNUMBER_STRING, &[0; 10], 10).unwrap();
        let Outcome::Done { status, info, .. } = ioctl(2, IOCTL_HID_GET_SERIALNUMBER_STRING, b);
        assert_eq!((status, info), (STATUS_SUCCESS, 10));
    }

    #[test]
    fn links_from_the_registry() {
        let v =
            w("\\\\?\\HID#VID_845E&PID_0001#0&0000&0&0&0#{378DE44C-56EF-11D1-BC8C-00A0C91405DD}");
        assert_eq!(
            link_for(&v),
            Some((
                1,
                w(
                    "\\??\\HID#VID_845E&PID_0001#0&0000&0&0&0#{378DE44C-56EF-11D1-BC8C-00A0C91405DD}"
                )
            ))
        );
        let k = w(
            "\\\\?\\hid#vid_845e&pid_0002#0&0000ffffffff0002845e&0&0&0#{884b96c3-56ef-11d1-bc8c-00a0c91405dd}",
        );
        assert_eq!(link_for(&k).map(|l| l.0), Some(2));
        for bad in [
            "\\\\?\\HID#VID_845E&PID_0001#0#{4D1E55B2-F16F-11CF-88CB-001111000030}",
            "\\\\?\\HID#VID_1234&PID_0001#0#{378DE44C-56EF-11D1-BC8C-00A0C91405DD}",
            "\\??\\HID#VID_845E&PID_0001#0#{378DE44C-56EF-11D1-BC8C-00A0C91405DD}",
            "\\\\?\\HID#VID_845E&PID_0001#..\\x#{378DE44C-56EF-11D1-BC8C-00A0C91405DD}",
        ] {
            assert_eq!(link_for(&w(bad)), None, "{bad}");
        }
        assert_eq!(link_for(&[0xd800]), None);
    }
}
