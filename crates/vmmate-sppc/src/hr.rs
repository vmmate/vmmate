//! HRESULTs the SL* functions return (slerror.h, winerror.h).

pub const S_OK: u32 = 0;
pub const E_INVALIDARG: u32 = 0x8007_0057;
pub const E_ACCESSDENIED: u32 = 0x8007_0005;
pub const E_OUTOFMEMORY: u32 = 0x8007_000e;
pub const E_FAIL: u32 = 0x8000_4005;
pub const SL_E_RIGHT_NOT_CONSUMED: u32 = 0xC004_F002;
pub const SL_E_VALUE_NOT_FOUND: u32 = 0xC004_F012;
pub const SL_E_RIGHT_NOT_GRANTED: u32 = 0xC004_F013;
pub const SL_E_PKEY_NOT_INSTALLED: u32 = 0xC004_F014;
pub const SL_E_PRODUCT_SKU_NOT_INSTALLED: u32 = 0xC004_F015;
pub const SL_E_NOT_SUPPORTED: u32 = 0xC004_F016;
pub const SL_E_INVALID_LICENSE: u32 = 0xC004_F01F;

/// HRESULT_FROM_WIN32.
pub const fn from_win32(e: u32) -> u32 {
    if e == 0 {
        S_OK
    } else {
        (e & 0xffff) | 0x8007_0000
    }
}
