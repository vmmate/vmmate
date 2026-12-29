//! vmmate-inputpane: the `FrameworkInputPane` class (`CLSID_FrameworkInputPane`), which Windows
//! serves from twinapi.dll and Wine does not have (docs/designs/winrt-classes.md).
//!
//! ImageGlass 10 asks for it with `CoCreateInstance(CLSID_FrameworkInputPane,
//! CLSCTX_INPROC_SERVER)` 10,878 times in nine seconds on Wine, gets REGDB_E_CLASSNOTREG every
//! time and leaves USER handles behind on each round until the server's handle table is full.
//! On a Windows desktop without a touch keyboard the class exists: `Advise` keeps the
//! handler, the handler is never called (the touch keyboard never shows), and `Location` is an
//! empty rectangle. That is the whole behaviour here.
//!
//! This module is the host-testable part: the handler table, the rectangle and the ids. The COM
//! object and the exports (`DllGetClassObject`, `DllCanUnloadNow`) are in `win`.

pub type Hresult = i32;

pub const S_OK: Hresult = 0;
pub const S_FALSE: Hresult = 1;
pub const E_NOINTERFACE: Hresult = 0x8000_4002_u32 as i32;
pub const E_POINTER: Hresult = 0x8000_4003_u32 as i32;
pub const E_INVALIDARG: Hresult = 0x8007_0057_u32 as i32;
pub const CLASS_E_NOAGGREGATION: Hresult = 0x8004_0110_u32 as i32;
pub const CLASS_E_CLASSNOTAVAILABLE: Hresult = 0x8004_0111_u32 as i32;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Guid {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

impl Guid {
    pub const fn from_u128(v: u128) -> Self {
        Self {
            d1: (v >> 96) as u32,
            d2: (v >> 80) as u16,
            d3: (v >> 64) as u16,
            d4: (v as u64).to_be_bytes(),
        }
    }

    /// The registry spelling: `{D5120AA3-46BA-44C5-822D-CA8092C1FC72}`.
    pub fn registry(&self) -> String {
        let d = &self.d4;
        format!(
            "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
            self.d1, self.d2, self.d3, d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
        )
    }
}

/// shobjidl_core.h.
pub const CLSID_FRAMEWORK_INPUT_PANE: Guid =
    Guid::from_u128(0xd5120aa3_46ba_44c5_822d_ca8092c1fc72);
pub const IID_IFRAMEWORK_INPUT_PANE: Guid = Guid::from_u128(0x5752238b_24f0_495a_82f1_2fd593056796);
/// Only stored: the touch keyboard never shows, so neither Showing nor Hiding is ever called.
pub const IID_IFRAMEWORK_INPUT_PANE_HANDLER: Guid =
    Guid::from_u128(0x226c537b_1e76_4d9e_a760_33db29922f18);
pub const IID_IUNKNOWN: Guid = Guid::from_u128(0x00000000_0000_0000_c000_000000000046);
pub const IID_ICLASS_FACTORY: Guid = Guid::from_u128(0x00000001_0000_0000_c000_000000000046);

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Where the input pane is on screen: nowhere (an empty rectangle), as on a desktop whose touch
/// keyboard is not showing.
pub const fn location() -> Rect {
    Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    }
}

/// The handlers of one input pane object, by cookie. Cookies are nonzero and unique among the
/// live entries (0 is never a valid cookie, as for every COM advise call).
pub struct Cookies<T> {
    next: u32,
    list: Vec<(u32, T)>,
}

impl<T> Default for Cookies<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Cookies<T> {
    pub const fn new() -> Self {
        Self {
            next: 1,
            list: Vec::new(),
        }
    }

    /// Stores `t` under a fresh cookie.
    pub fn add(&mut self, t: T) -> u32 {
        loop {
            let c = self.next;
            self.next = self.next.wrapping_add(1).max(1);
            if !self.list.iter().any(|(k, _)| *k == c) {
                self.list.push((c, t));
                return c;
            }
        }
    }

    /// The entry of cookie `c`, taken out (None: no such cookie).
    pub fn remove(&mut self, c: u32) -> Option<T> {
        let i = self.list.iter().position(|(k, _)| *k == c)?;
        Some(self.list.swap_remove(i).1)
    }

    /// Every entry, taken out.
    pub fn drain(&mut self) -> Vec<T> {
        self.list.drain(..).map(|(_, t)| t).collect()
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

#[cfg(windows)]
mod win;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookies_are_nonzero_unique_and_removed_once() {
        let mut c = Cookies::new();
        let a = c.add("a");
        let b = c.add("b");
        assert!(a != 0 && b != 0 && a != b);
        assert_eq!(c.len(), 2);
        assert_eq!(c.remove(a), Some("a"));
        assert_eq!(c.remove(a), None, "a cookie is valid once");
        assert_eq!(c.remove(0), None);
        assert_eq!(c.remove(0xdead), None);
        assert_eq!(c.drain(), ["b"]);
        assert!(c.is_empty());
    }

    #[test]
    fn cookie_wrap_skips_zero_and_live_cookies() {
        let mut c = Cookies::new();
        let first = c.add(1);
        c.next = u32::MAX;
        assert_eq!(c.add(2), u32::MAX);
        let n = c.add(3);
        assert_ne!(n, 0, "0 is never a cookie");
        assert_ne!(n, first, "a live cookie is never given twice");
        assert_eq!(n, 2);
    }

    #[test]
    fn location_is_an_empty_rectangle() {
        assert_eq!(location(), Rect::default());
    }

    #[test]
    fn ids_have_the_sdk_spelling() {
        assert_eq!(
            CLSID_FRAMEWORK_INPUT_PANE.registry(),
            "{D5120AA3-46BA-44C5-822D-CA8092C1FC72}"
        );
        assert_eq!(
            IID_IFRAMEWORK_INPUT_PANE.registry(),
            "{5752238B-24F0-495A-82F1-2FD593056796}"
        );
        assert_eq!(
            IID_IFRAMEWORK_INPUT_PANE_HANDLER.registry(),
            "{226C537B-1E76-4D9E-A760-33DB29922F18}"
        );
        assert_eq!(IID_IUNKNOWN.d4, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
    }
}
