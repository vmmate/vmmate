//! Display modes as Direct3D 9 and DXGI report them (host-testable).
//!
//! The modes are the system's (`EnumDisplaySettings`, `com/sysmodes.rs`): with winemagic
//! (the headless display) win32u emulates them, 8, 16 and 32 bpp at the common sizes up to
//! the virtual screen, and a mode change is virtual. This module filters
//! and orders that list per API and picks modes; it has no Windows calls.

/// One display mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    /// Bits per pixel (8, 16, 32).
    pub bpp: u32,
    /// Refresh rate in Hz (0: the driver's default).
    pub hz: u32,
}

/// The modes of one depth, without duplicates, ascending by width, height and refresh rate,
/// like a Windows driver's list (D3D9 EnumAdapterModes, DXGI GetDisplayModeList).
pub fn of_depth(all: &[Mode], bpp: u32) -> Vec<Mode> {
    let mut v: Vec<Mode> = all.iter().copied().filter(|m| m.bpp == bpp).collect();
    v.sort_unstable_by_key(|m| (m.width, m.height, m.hz));
    v.dedup();
    v
}

/// The mode of `modes` closest to `width` x `height` (0 x 0: `current`'s size) and `hz`
/// (0: any, the current rate preferred): the same size first, then the smallest size
/// difference. None when `modes` is empty.
pub fn closest(modes: &[Mode], width: u32, height: u32, hz: u32, current: Mode) -> Option<Mode> {
    let (w, h) = if width == 0 || height == 0 {
        (current.width, current.height)
    } else {
        (width, height)
    };
    let want_hz = if hz == 0 { current.hz } else { hz };
    modes.iter().copied().min_by_key(|m| {
        let size =
            (i64::from(m.width) - i64::from(w)).abs() + (i64::from(m.height) - i64::from(h)).abs();
        let rate = (i64::from(m.hz) - i64::from(want_hz)).abs();
        (size, rate)
    })
}

/// Whether `modes` holds `width` x `height` at `bpp` (and `hz` unless 0).
pub fn has(modes: &[Mode], width: u32, height: u32, bpp: u32, hz: u32) -> bool {
    modes
        .iter()
        .any(|m| m.width == width && m.height == height && m.bpp == bpp && (hz == 0 || m.hz == hz))
}

/// The display depth of a D3D9 display (adapter) format; None: not a display format.
pub fn d3d9_depth(format: u32) -> Option<u32> {
    match format {
        // D3DFMT_X8R8G8B8, A8R8G8B8, A2R10G10B10
        22 | 21 | 35 => Some(32),
        // D3DFMT_R5G6B5, X1R5G5B5, A1R5G5B5
        23..=25 => Some(16),
        // D3DFMT_P8
        41 => Some(8),
        _ => None,
    }
}

/// The D3D9 adapter format of a display depth (GetAdapterDisplayMode, GetDisplayMode).
pub fn d3d9_format(bpp: u32) -> u32 {
    match bpp {
        16 => 23, // D3DFMT_R5G6B5
        8 => 41,  // D3DFMT_P8
        _ => 22,  // D3DFMT_X8R8G8B8
    }
}

/// The display depth of a DXGI format's modes: the 16-bit formats list 16 bpp modes,
/// every other format the 32 bpp ones (as before this list came from the system: apps
/// enumerate with R8G8B8A8, B8G8R8A8, R10G10B10A2 or R16G16B16A16_FLOAT and expect modes).
pub fn dxgi_depth(format: u32) -> u32 {
    match format {
        // DXGI_FORMAT_B5G6R5_UNORM, B5G5R5A1_UNORM, B4G4R4A4_UNORM
        85 | 86 | 115 => 16,
        _ => 32,
    }
}

/// The list when the system lists nothing (no display driver modes): the virtual screen's
/// size and the common smaller ones at 16 and 32 bpp.
pub fn fallback(screen_w: u32, screen_h: u32, hz: u32) -> Vec<Mode> {
    const SIZES: [(u32, u32); 14] = [
        (640, 480),
        (800, 600),
        (1024, 768),
        (1152, 864),
        (1280, 720),
        (1280, 800),
        (1280, 1024),
        (1366, 768),
        (1440, 900),
        (1600, 900),
        (1680, 1050),
        (1920, 1080),
        (1920, 1200),
        (2560, 1440),
    ];
    let mut v = Vec::new();
    for bpp in [16, 32] {
        for (w, h) in SIZES
            .iter()
            .copied()
            .chain(std::iter::once((screen_w, screen_h)))
        {
            if w <= screen_w && h <= screen_h {
                v.push(Mode {
                    width: w,
                    height: h,
                    bpp,
                    hz,
                });
            }
        }
    }
    v.sort_unstable_by_key(|m| (m.bpp, m.width, m.height));
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(width: u32, height: u32, bpp: u32, hz: u32) -> Mode {
        Mode {
            width,
            height,
            bpp,
            hz,
        }
    }

    #[test]
    fn of_depth_filters_sorts_and_dedups() {
        let all = [
            m(1920, 1080, 32, 60),
            m(640, 480, 32, 60),
            m(640, 480, 16, 60),
            m(800, 600, 32, 60),
            m(640, 480, 32, 60),
            m(800, 600, 32, 120),
        ];
        assert_eq!(
            of_depth(&all, 32),
            vec![
                m(640, 480, 32, 60),
                m(800, 600, 32, 60),
                m(800, 600, 32, 120),
                m(1920, 1080, 32, 60)
            ]
        );
        assert_eq!(of_depth(&all, 16), vec![m(640, 480, 16, 60)]);
        assert!(of_depth(&all, 8).is_empty());
    }

    #[test]
    fn closest_prefers_size_then_rate() {
        let cur = m(1920, 1080, 32, 60);
        let modes = [
            m(640, 480, 32, 60),
            m(800, 600, 32, 60),
            m(800, 600, 32, 120),
            cur,
        ];
        assert_eq!(closest(&modes, 800, 600, 0, cur), Some(m(800, 600, 32, 60)));
        assert_eq!(
            closest(&modes, 800, 600, 120, cur),
            Some(m(800, 600, 32, 120))
        );
        assert_eq!(closest(&modes, 810, 590, 0, cur), Some(m(800, 600, 32, 60)));
        assert_eq!(closest(&modes, 0, 0, 0, cur), Some(cur));
        assert_eq!(closest(&[], 800, 600, 0, cur), None);
    }

    #[test]
    fn depths() {
        assert_eq!(d3d9_depth(22), Some(32));
        assert_eq!(d3d9_depth(23), Some(16));
        assert_eq!(d3d9_depth(24), Some(16));
        assert_eq!(d3d9_depth(77), None);
        assert_eq!(d3d9_format(16), 23);
        assert_eq!(d3d9_format(32), 22);
        assert_eq!(dxgi_depth(85), 16);
        assert_eq!(dxgi_depth(87), 32);
        assert_eq!(dxgi_depth(28), 32);
    }

    #[test]
    fn fallback_has_screen_and_smaller_sizes() {
        let v = fallback(1280, 720, 60);
        assert!(has(&v, 1280, 720, 32, 60));
        assert!(has(&v, 640, 480, 16, 0));
        assert!(!has(&v, 1920, 1080, 32, 0));
        assert!(!has(&v, 1024, 768, 32, 0));
    }
}
