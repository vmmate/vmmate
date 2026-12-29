//! Window DCs without a window surface: drawing from a process that does not own the window.
//!
//! Wine gives a window's surface only to the process that created the window. A DC that
//! another process gets for it (`GetDC(hwnd)`) has no surface, so its drawing goes to the
//! display driver's own DC functions, which in the null driver discard it. Chromium (all
//! Electron apps) depends on this path: its compositor runs in the GPU process and, with
//! software compositing, presents each frame with `BitBlt` into the browser process's
//! window. winex11 draws such blits on the X server; winemagic writes them into the
//! window's frame file, which is shared by path, so the owner, every other process and
//! VMMate see one picture.
//!
//! The C glue forwards `user_driver_funcs.pGetDC/pReleaseDC` (where a DC is, in screen
//! coordinates, and which top-level window it draws on) and the GDI `PutImage` entry
//! (32-bit pixels for a device rectangle; GDI converts every other format first).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::{Image, with_window_frame};

/// Where a display DC draws: its top-level window and its device origin on the screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Target {
    pub top: u64,
    pub origin: (i32, i32),
}

fn dcs() -> &'static Mutex<HashMap<u64, Target>> {
    static DCS: OnceLock<Mutex<HashMap<u64, Target>>> = OnceLock::new();
    DCS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn set(hdc: u64, target: Target) {
    if let Ok(mut m) = dcs().lock() {
        m.insert(hdc, target);
    }
}

pub fn release(hdc: u64) {
    if let Ok(mut m) = dcs().lock() {
        m.remove(&hdc);
    }
}

pub fn target(hdc: u64) -> Option<Target> {
    dcs().lock().ok()?.get(&hdc).copied()
}

/// Device-space clip rectangles -> screen space.
fn to_screen(origin: (i32, i32), clips: &[[i32; 4]]) -> Vec<[i32; 4]> {
    clips
        .iter()
        .map(|c| {
            [
                c[0].saturating_add(origin.0),
                c[1].saturating_add(origin.1),
                c[2].saturating_add(origin.0),
                c[3].saturating_add(origin.1),
            ]
        })
        .collect()
}

/// Draw `img` at device position (`dx`, `dy`) of `hdc`, inside the device-space `clips`.
/// DCs whose window has no frame (not a VMMate window) are ignored, as before.
pub fn put(hdc: u64, dx: i32, dy: i32, img: &Image, clips: &[[i32; 4]]) {
    let Some(t) = target(hdc) else { return };
    let clips = to_screen(t.origin, clips);
    with_window_frame(t.top, |f| {
        f.put(t.origin.0 + dx, t.origin.1 + dy, img, &clips)
    });
}

// ---------------- C ABI for engine/winemagic/glue.c ----------------

/// A window DC was (re)bound: `top` is its top-level window, (`origin_x`, `origin_y`) the
/// screen position of its device (0, 0). From `pGetDC`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_dc_set(hdc: u64, top: u64, origin_x: i32, origin_y: i32) {
    set(
        hdc,
        Target {
            top,
            origin: (origin_x, origin_y),
        },
    );
}

/// The DC was released (`pReleaseDC`) or deleted.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_dc_release(hdc: u64) {
    release(hdc);
}

/// GDI `PutImage` on a window DC: copy the `w` x `h` pixels at (`src_x`, `src_y`) of a
/// 32-bit image (`src_h` rows of |`stride`| bytes, negative = bottom-up, `src_w` pixels
/// wide) to device position (`dst_x`, `dst_y`), clipped to `count` device rectangles
/// (`rects`: left, top, right, bottom each; none = no extra clip).
///
/// # Safety
/// `bits` points to `src_h * |stride|` readable bytes; `rects` to `4 * count` i32 (or is
/// null when `count` is 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_dc_put(
    hdc: u64,
    rects: *const i32,
    count: u32,
    bits: *const u8,
    stride: i32,
    src_w: u32,
    src_h: u32,
    src_x: i32,
    src_y: i32,
    dst_x: i32,
    dst_y: i32,
    w: u32,
    h: u32,
) {
    if bits.is_null() || stride == 0 || (count > 0 && rects.is_null()) {
        return;
    }
    let pitch = stride.unsigned_abs() as usize;
    if pitch < src_w as usize * 4 {
        return;
    }
    // SAFETY: per the contract.
    let bits = unsafe { std::slice::from_raw_parts(bits, pitch * src_h as usize) };
    let clips: Vec<[i32; 4]> = if count == 0 {
        Vec::new()
    } else {
        // SAFETY: per the contract.
        let r = unsafe { std::slice::from_raw_parts(rects, count as usize * 4) };
        r.as_chunks::<4>().0.to_vec()
    };
    let img = Image {
        bits,
        stride: stride as isize,
        src_w,
        src_h,
        x: src_x,
        y: src_y,
        w,
        h,
    };
    put(hdc, dst_x, dst_y, &img, &clips);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Frame, read, with_foreign_frame};

    fn dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-dc-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn px(s: &crate::Snapshot, x: usize, y: usize) -> [u8; 3] {
        let o = (y * s.width as usize + x) * 3;
        [s.rgb[o], s.rgb[o + 1], s.rgb[o + 2]]
    }

    /// The owner's frame, written through a second, independent mapping (what another
    /// process gets): device origin, clip rects, bottom-up source and the source offset
    /// all land where GDI would put them.
    #[test]
    fn foreign_put_lands_in_owner_frame_with_origin_clip_and_bottom_up_rows() {
        let d = dir("put");
        let mut owner = Frame::create(&d, 0x30, 6, 4).unwrap();
        // window surface's pixel (0,0) is screen (100, 200)
        owner.set_rects(
            [100, 200, 106, 204],
            [101, 201, 105, 204],
            [100, 200, 106, 204],
        );
        // 3x2 bottom-up source: memory row 0 = image row 1 (green), row 1 = image row 0 (red)
        let red = [0u8, 0, 255, 0];
        let green = [0u8, 255, 0, 0];
        let bits: Vec<u8> = [green, green, green, red, red, red].concat();
        let img = Image {
            bits: &bits,
            stride: -12,
            src_w: 3,
            src_h: 2,
            x: 1, // skip source column 0
            y: 0,
            w: 2,
            h: 2,
        };
        // DC origin = client origin (101, 201); draw at device (1, 1) -> surface (2, 2)
        // clip: device x < 2 only, so surface column 3 stays untouched
        with_foreign_frame(&d, 0x30, |f| {
            f.put(101 + 1, 201 + 1, &img, &[[101, 201, 101 + 2, 201 + 10]]);
        });
        let s = read(&d, 0x30).unwrap();
        assert_eq!(
            px(&s, 2, 2),
            [255, 0, 0],
            "image row 0 is red (bottom-up source)"
        );
        assert_eq!(px(&s, 2, 3), [0, 255, 0], "image row 1 is green");
        assert_eq!(px(&s, 3, 2), [0, 0, 0], "clipped out");
        assert_eq!(px(&s, 1, 2), [0, 0, 0], "left of the destination");
        assert!(!s.gpu, "GDI drawing is not a GPU present");
        drop(owner);
        assert!(read(&d, 0x30).is_err(), "owner removes its file");
    }

    /// The DC table maps device coordinates through `vmm_dc_set` origins; unknown DCs and
    /// released DCs draw nothing.
    #[test]
    fn dc_table_routes_puts_and_forgets_released_dcs() {
        let d = dir("table");
        // SAFETY: test-only, single env var for this process's frame lookups.
        unsafe { std::env::set_var("VMMATE_FRAMES", &d) };
        let mut owner = Frame::create(&d, 0x40, 4, 4).unwrap();
        owner.set_rects([10, 10, 14, 14], [10, 10, 14, 14], [10, 10, 14, 14]);
        let white = [255u8; 4 * 4 * 4];
        let put = |hdc| {
            // SAFETY: white is 4 rows of 16 bytes; no clip rects.
            unsafe {
                vmm_dc_put(
                    hdc,
                    std::ptr::null(),
                    0,
                    white.as_ptr(),
                    16,
                    4,
                    4,
                    0,
                    0,
                    1,
                    1,
                    1,
                    1,
                )
            }
        };
        put(0x99); // unknown DC: ignored
        assert_eq!(px(&read(&d, 0x40).unwrap(), 1, 1), [0, 0, 0]);
        vmm_dc_set(0x99, 0x40, 11, 10); // device (0,0) = screen (11,10) = surface (1,0)
        put(0x99); // device (1,1) -> surface (2,1)
        let s = read(&d, 0x40).unwrap();
        assert_eq!(px(&s, 2, 1), [255, 255, 255]);
        assert_eq!(px(&s, 1, 1), [0, 0, 0]);
        vmm_dc_release(0x99);
        assert_eq!(target(0x99), None);
        drop(owner);
    }

    /// A resized surface replaces the file; a writer holding the old mapping notices and
    /// re-maps, and dropping the old surface leaves the new file in place.
    #[test]
    fn replaced_frame_file_is_remapped_and_survives_old_owner_drop() {
        let d = dir("replace");
        let old = Frame::create(&d, 0x50, 2, 2).unwrap();
        with_foreign_frame(&d, 0x50, |f| assert_eq!(f.width, 2));
        let new = Frame::create(&d, 0x50, 3, 3).unwrap();
        drop(old); // owner releases the previous surface after creating the new one
        let s = read(&d, 0x50).expect("new frame file still there");
        assert_eq!((s.width, s.height), (3, 3));
        with_foreign_frame(&d, 0x50, |f| assert_eq!(f.width, 3, "re-mapped"));
        drop(new);
        assert!(read(&d, 0x50).is_err());
    }
}
