// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! A HEIF decoder that is installed but not ready (an engine whose media library predates HEIF
//! decoding): HEIF files and the HEIF container are not ours, so Wine answers as
//! it does without a HEIF decoder (WINCODEC_ERR_COMPONENTNOTFOUND). Its own process: the hooks
//! are once per process.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use vmmate_wic::codec::{Kind, heif};

static READY: AtomicBool = AtomicBool::new(false);
static ASKED: AtomicUsize = AtomicUsize::new(0);

fn ready() -> bool {
    ASKED.fetch_add(1, Ordering::SeqCst);
    READY.load(Ordering::SeqCst)
}

fn never(_: &[u8], _: u32, _: u32, _: &mut [u8], _: usize) -> bool {
    panic!("no decode without readiness")
}

#[test]
fn not_ready_means_not_ours() {
    let heic = *b"\0\0\0\x18ftypheic\0\0\0\0mif1heic";
    let png = *b"\x89PNG\r\n\x1a\n";
    assert_eq!(Kind::sniff(&heic), None, "no hook");
    heif::set_hw(never);
    heif::set_ready(ready);
    assert_eq!(Kind::sniff(&heic), None);
    assert_eq!(Kind::from_container(&Kind::Heif.container()), None);
    assert!(!heif::has_hw());
    // other formats never ask (the check may load the media library)
    let n = ASKED.load(Ordering::SeqCst);
    assert_eq!(Kind::sniff(&png), Some(Kind::Png));
    assert_eq!(ASKED.load(Ordering::SeqCst), n);
    READY.store(true, Ordering::SeqCst);
    assert_eq!(Kind::sniff(&heic), Some(Kind::Heif));
    assert_eq!(
        Kind::from_container(&Kind::Heif.container()),
        Some(Kind::Heif)
    );
}
