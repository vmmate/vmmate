//! Load configuration directory: the fields a loader acts on (security cookie, SafeSEH,
//! Control Flow Guard, dependent-load flags). A field is present only when the structure's own
//! `Size` (and the directory size) covers it, as the Windows and Wine loaders check.

use crate::error::Result;
use crate::image::{Pe, dir};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadConfig {
    /// The structure's self-declared size (clamped to the directory size).
    pub size: u32,
    /// `LOAD_LIBRARY_SEARCH_*` flags for this image's static dependencies.
    pub dependent_load_flags: Option<u16>,
    /// RVA of the `/GS` cookie the loader must randomise.
    pub security_cookie_rva: Option<u32>,
    /// 32-bit SafeSEH table (RVA, count).
    pub se_handler_table: Option<(u32, u32)>,
    /// CFG check-function pointer slot (RVA) the loader fills.
    pub guard_cf_check_rva: Option<u32>,
    pub guard_cf_dispatch_rva: Option<u32>,
    pub guard_cf_function_table: Option<(u32, u64)>,
    pub guard_flags: Option<u32>,
    /// RVA of the CHPE metadata (64-bit only): set in ARM64X hybrids and ARM64EC images,
    /// which x86-64 processes load through their ARM64EC half (arm64-wine.md §9).
    pub chpe_metadata_rva: Option<u32>,
}

/// `IMAGE_LOAD_CONFIG_DIRECTORY64.CHPEMetadataPointer`.
const CHPE_METADATA64: u32 = 0xc8;

/// Whether `pe` is an ARM64X hybrid (machine ARM64 with CHPE metadata): one file with a native
/// arm64 half and an ARM64EC half, loadable by arm64 and by x86-64 (emulated) processes alike.
pub fn is_arm64x(pe: &Pe<'_>) -> bool {
    pe.machine == crate::image::machine::ARM64
        && parse(pe)
            .ok()
            .flatten()
            .is_some_and(|lc| lc.chpe_metadata_rva.is_some())
}

struct Offsets {
    dependent_load_flags: u32,
    cookie: u32,
    seh_table: u32,
    seh_count: u32,
    cf_check: u32,
    cf_dispatch: u32,
    cf_table: u32,
    cf_count: u32,
    guard_flags: u32,
}

const OFF32: Offsets = Offsets {
    dependent_load_flags: 0x36,
    cookie: 0x3c,
    seh_table: 0x40,
    seh_count: 0x44,
    cf_check: 0x48,
    cf_dispatch: 0x4c,
    cf_table: 0x50,
    cf_count: 0x54,
    guard_flags: 0x58,
};
const OFF64: Offsets = Offsets {
    dependent_load_flags: 0x4e,
    cookie: 0x58,
    seh_table: 0x60,
    seh_count: 0x68,
    cf_check: 0x70,
    cf_dispatch: 0x78,
    cf_table: 0x80,
    cf_count: 0x88,
    guard_flags: 0x90,
};

pub fn parse(pe: &Pe<'_>) -> Result<Option<LoadConfig>> {
    let Some(d) = pe.dir(dir::LOAD_CONFIG) else {
        return Ok(None);
    };
    let own = pe.u32_at(d.rva, "load config size")?;
    let size = own.min(d.size);
    let (o, ps) = if pe.is_64() {
        (&OFF64, 8u32)
    } else {
        (&OFF32, 4u32)
    };
    let has = |off: u32, w: u32| off + w <= size;
    let ptr = |off: u32| -> Result<Option<u64>> {
        if has(off, ps) {
            pe.ptr_at(d.rva + off, "load config").map(Some)
        } else {
            Ok(None)
        }
    };
    let va_rva = |v: Option<u64>| v.filter(|&v| v != 0).and_then(|v| pe.va_to_rva(v));
    let mut lc = LoadConfig {
        size,
        ..Default::default()
    };
    if has(o.dependent_load_flags, 2) {
        lc.dependent_load_flags = Some(pe.u16_at(d.rva + o.dependent_load_flags, "load config")?);
    }
    lc.security_cookie_rva = va_rva(ptr(o.cookie)?);
    if !pe.is_64()
        && let (Some(t), Some(n)) = (va_rva(ptr(o.seh_table)?), ptr(o.seh_count)?)
    {
        lc.se_handler_table = Some((t, n as u32));
    }
    lc.guard_cf_check_rva = va_rva(ptr(o.cf_check)?);
    lc.guard_cf_dispatch_rva = va_rva(ptr(o.cf_dispatch)?);
    if let (Some(t), Some(n)) = (va_rva(ptr(o.cf_table)?), ptr(o.cf_count)?) {
        lc.guard_cf_function_table = Some((t, n));
    }
    if has(o.guard_flags, 4) {
        lc.guard_flags = Some(pe.u32_at(d.rva + o.guard_flags, "load config")?);
    }
    if pe.is_64() {
        lc.chpe_metadata_rva = va_rva(ptr(CHPE_METADATA64)?);
    }
    Ok(Some(lc))
}
