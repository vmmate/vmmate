// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
use super::*;

fn env<'e>(pairs: &'e [(&'e str, &'e str)]) -> impl Fn(&str) -> Option<&'e [u8]> + 'e {
    move |k| {
        pairs
            .iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.as_bytes())
    }
}

#[test]
fn on_unless_zero() {
    assert!(wanted(&env(&[])));
    assert!(wanted(&env(&[("VMMATE_WINESERVER_QOS", "1")])));
    assert!(wanted(&env(&[("VMMATE_WINESERVER_QOS", "")])));
    assert!(!wanted(&env(&[("VMMATE_WINESERVER_QOS", "0")])));
    assert!(!wanted(&env(&[("VMMATE_WINESERVER_QOS", "00")])));
    assert!(wanted(&env(&[("VMMATE_WINESERVER_QOS", "10")])));
    assert!(
        wanted(&env(&[("VMMATE_SRV_QOS", "0")])),
        "the native server's switch is its own"
    );
}

#[test]
fn start_line() {
    let mut b = [0u8; 128];
    let n = line(&mut b, true, 0, USER_INTERACTIVE);
    assert_eq!(
        &b[..n],
        b"wineserver: vmmate: main loop QoS 0x21 USER_INTERACTIVE (asked USER_INTERACTIVE)\n"
    );
    let n = line(&mut b, false, 0, 0x15);
    assert_eq!(
        &b[..n],
        b"wineserver: vmmate: main loop QoS 0x15 DEFAULT (VMMATE_WINESERVER_QOS=0: inherited)\n"
    );
    let n = line(&mut b, true, 1, 0x09);
    assert_eq!(
        &b[..n],
        b"wineserver: vmmate: main loop QoS 0x09 BACKGROUND (USER_INTERACTIVE refused: 1)\n"
    );
    let n = line(&mut b, true, 0, 0);
    assert_eq!(&b[..n], b"wineserver: vmmate: main loop QoS 0x00 UNSPECIFIED (asked USER_INTERACTIVE, not in effect: no QoS classes here)\n");
    let n = line(&mut b, true, -1, USER_INTERACTIVE);
    assert_eq!(
        &b[..n],
        b"wineserver: vmmate: main loop QoS 0x21 USER_INTERACTIVE (in effect; the call returned -1)\n"
    );
    assert_eq!(class_name(0x33), "other");
}

#[test]
fn default_asks_user_interactive() {
    std::thread::spawn(|| {
        let (on, ret, after) = apply(&env(&[]));
        assert!(on);
        assert_eq!(ret, 0);
        if cfg!(target_os = "macos") {
            assert_eq!(after, USER_INTERACTIVE);
        }
    })
    .join()
    .unwrap();
}

#[test]
fn kill_switch_leaves_the_class() {
    std::thread::spawn(|| {
        // SAFETY: plain call on this thread.
        let before = unsafe { qos_class_self() };
        let (on, ret, after) = apply(&env(&[("VMMATE_WINESERVER_QOS", "0")]));
        assert!(!on);
        assert_eq!(ret, 0);
        assert_eq!(after, before);
    })
    .join()
    .unwrap();
}
