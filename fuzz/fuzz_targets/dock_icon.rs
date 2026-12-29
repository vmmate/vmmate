//! Dock icons (present-icon v2): the controller's bounded .ico decoder (crates/vmmate/src/apps/icon.rs,
//! included as is) on untrusted bytes, then vmmate-dockicon's composer on whatever decodes: source
//! choice, full-tile detection, Scale2x, light and dark tiles, and art mode (render_art). Run with debug assertions (-a) and
//! the default sanitizer: the decoder inflates through zlib's C uncompress.
#![no_main]

use libfuzzer_sys::fuzz_target;

#[allow(
    dead_code,
    reason = "the decoder's other entry points serve the controller"
)]
#[path = "../../crates/vmmate/src/apps/icon.rs"]
mod icon;

/// What icon.rs's PNG encoder (not fuzzed here) needs of the controller's util module.
mod util {
    pub fn png_chunk(_: &mut Vec<u8>, _: &[u8; 4], _: &[u8]) {}
    pub fn zlib(_: &[u8]) -> Result<Vec<u8>, ()> {
        Err(())
    }
}

fuzz_target!(|data: &[u8]| {
    let mut budget = icon::Budget::default();
    let imgs: Vec<vmmate_dockicon::Image> = icon::decode_ico_all_within(data, &mut budget)
        .into_iter()
        .filter_map(|r| vmmate_dockicon::Image::from_rgba(r.w, r.h, r.px))
        .collect();
    let _ = icon::decode_dib(data);
    if imgs.is_empty() {
        return;
    }
    let _ = vmmate_dockicon::full_tile(&imgs);
    let _ = vmmate_dockicon::art_fill(&imgs, 512);
    for img in &imgs {
        let _ = vmmate_dockicon::wine_stock_icon(img);
    }
    let light = vmmate_dockicon::auto_tile(&imgs);
    let dark = vmmate_dockicon::auto_dark_tile(&imgs);
    for px in [16, 32, 128] {
        for t in [light, dark] {
            if let Some(img) = vmmate_dockicon::render_tile(&imgs, px, t) {
                assert_eq!((img.w(), img.h()), (px, px));
            }
        }
        // art mode (VMMATE_DOCK_ART): classing, Scale2x/3x chains, edge reconstruction, backplate
        for dark in [false, true] {
            if let Some(img) = vmmate_dockicon::render_art(&imgs, px, dark) {
                assert_eq!((img.w(), img.h()), (px, px));
            }
        }
    }
});
