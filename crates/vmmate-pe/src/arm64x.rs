//! ARM64X hybrid images (docs/designs/arm64-wine.md §9): one file holding a native arm64 half and
//! an ARM64EC half. Its headers describe the native view. The ARM64EC view, which an x86-64 process
//! sees, is the same headers after the ARM64X dynamic value relocations of the load configuration's
//! DVRT: they set the machine to AMD64, the EC entry point and the EC export/import/exception
//! directories. [`ec_view`] applies those relocations to a parsed image.

use crate::image::{DataDir, Pe, dir, machine};
use crate::loadcfg;

/// `IMAGE_LOAD_CONFIG_DIRECTORY64` fields locating the dynamic value relocation table.
const DVRT_VA: u32 = 0xc0;
const DVRT_OFFSET: u32 = 0xe0;
const DVRT_SECTION: u32 = 0xe4;
/// `IMAGE_DYNAMIC_RELOCATION_ARM64X`.
const SYMBOL_ARM64X: u64 = 6;

/// One ARM64X "value" relocation: write `size` bytes of `value` at `rva` in the EC view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Value {
    pub rva: u32,
    pub size: u8,
    pub value: u64,
}

/// The ARM64X value relocations of `pe` (empty when it has none). Zero-fill and delta records
/// are skipped: the views' headers differ only by values.
pub fn values(pe: &Pe<'_>) -> Vec<Value> {
    let mut out = Vec::new();
    let _ = values_into(pe, &mut out);
    out
}

fn values_into(pe: &Pe<'_>, out: &mut Vec<Value>) -> Option<()> {
    if !pe.is_64() {
        return None;
    }
    let d = pe.dir(dir::LOAD_CONFIG)?;
    let size = pe.u32_at(d.rva, "load config").ok()?.min(d.size);
    let va = if size >= DVRT_VA + 8 {
        pe.ptr_at(d.rva.checked_add(DVRT_VA)?, "load config").ok()?
    } else {
        0
    };
    let table = if va != 0 {
        pe.va_to_rva(va)?
    } else if size >= DVRT_SECTION + 2 {
        let off = pe
            .u32_at(d.rva.checked_add(DVRT_OFFSET)?, "load config")
            .ok()?;
        let sec = pe
            .u16_at(d.rva.checked_add(DVRT_SECTION)?, "load config")
            .ok()? as usize;
        let s = pe.sections().get(sec.checked_sub(1)?)?;
        s.virtual_address.checked_add(off)?
    } else {
        return None;
    };
    // IMAGE_DYNAMIC_RELOCATION_TABLE { Version = 1, Size }, then
    // IMAGE_DYNAMIC_RELOCATION64 { Symbol (u64), BaseRelocSize (u32) } + base relocation blocks.
    if pe.u32_at(table, "dvrt").ok()? != 1 {
        return None;
    }
    let end = table
        .checked_add(8)?
        .checked_add(pe.u32_at(table + 4, "dvrt").ok()?)?;
    let mut p = table + 8;
    while p.checked_add(12)? <= end {
        let symbol =
            pe.u32_at(p, "dvrt").ok()? as u64 | (pe.u32_at(p + 4, "dvrt").ok()? as u64) << 32;
        let blocks_end = (p + 12)
            .checked_add(pe.u32_at(p + 8, "dvrt").ok()?)?
            .min(end);
        let mut q = p + 12;
        while symbol == SYMBOL_ARM64X && q.checked_add(8)? <= blocks_end {
            let page = pe.u32_at(q, "dvrt block").ok()?;
            let block = pe.u32_at(q + 4, "dvrt block").ok()?;
            if block < 8 {
                break;
            }
            let block_end = q.checked_add(block)?.min(blocks_end);
            let mut e = q + 8;
            while e.checked_add(2)? <= block_end {
                // IMAGE_DVRT_ARM64X_FIXUP_RECORD: Offset:12, Type:2, Size:2
                let w = pe.u16_at(e, "dvrt record").ok()?;
                e = e.checked_add(2)?;
                let (off, kind, meta) = ((w & 0xfff) as u32, (w >> 12) & 3, (w >> 14) & 3);
                match kind {
                    1 => {
                        let n = 1u32 << meta;
                        let bytes = pe.bytes_at(e, n as usize, "dvrt value").ok()?;
                        let mut v = [0u8; 8];
                        v[..n as usize].copy_from_slice(bytes);
                        out.push(Value {
                            rva: page.checked_add(off)?,
                            size: n as u8,
                            value: u64::from_le_bytes(v),
                        });
                        e = e.checked_add(n)?;
                    }
                    2 => e = e.checked_add(2)?, // delta: a 16-bit scaled offset follows
                    _ => {}                     // zero fill (also the padding record)
                }
            }
            q = block_end;
        }
        p = blocks_end;
    }
    Some(())
}

/// The ARM64EC view of an ARM64X image, as an x86-64 process loads it: machine AMD64, the EC
/// entry point and the EC data directories (exports above all). None when `pe` is not ARM64X.
pub fn ec_view<'a>(pe: &Pe<'a>) -> Option<Pe<'a>> {
    if !loadcfg::is_arm64x(pe) {
        return None;
    }
    let lfanew = pe.u32_at(0x3c, "e_lfanew").ok()?;
    let machine_at = lfanew.checked_add(4)?;
    let opt = lfanew.checked_add(24)?;
    let entry_at = opt.checked_add(16)?;
    let dirs = opt.checked_add(112)?; // PE32+ optional header: data directories at +112
    let dirs_end = dirs.checked_add(16 * 8)?;
    let mut v = pe.clone();
    for r in values(pe) {
        match (r.rva, r.size) {
            (a, 2) if a == machine_at => v.machine = r.value as u16,
            (a, 4) if a == entry_at => v.entry_point = r.value as u32,
            (a, 4) if a >= dirs && a < dirs_end => {
                let i = ((a - dirs) / 8) as usize;
                let mut d = v.dir(i).unwrap_or_default();
                if (a - dirs) % 8 == 0 {
                    d.rva = r.value as u32;
                } else {
                    d.size = r.value as u32;
                }
                v.set_dir(i, d);
            }
            _ => {}
        }
    }
    (v.machine == machine::AMD64).then_some(v)
}

/// Data directory `i` of the EC view (convenience for callers that only need one).
pub fn ec_dir(pe: &Pe<'_>, i: usize) -> Option<DataDir> {
    ec_view(pe)?.dir(i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::testpe;

    const BASE: u64 = 0x1_8000_0000;

    /// A PE32+ whose load configuration (RVA 0x1000) names a DVRT at RVA 0x1100 holding one
    /// ARM64X relocation with `blocks` (page, [(offset, 4-byte value)]).
    fn image(blocks: &[(u32, &[(u16, u32)])]) -> Vec<u8> {
        let mut b = vec![0u8; 0x400];
        b[0..4].copy_from_slice(&0x100u32.to_le_bytes());
        b[DVRT_VA as usize..DVRT_VA as usize + 8].copy_from_slice(&(BASE + 0x1100).to_le_bytes());
        let mut relocs = Vec::new();
        for (page, recs) in blocks {
            let size = 8 + recs.len() as u32 * 6;
            relocs.extend_from_slice(&page.to_le_bytes());
            relocs.extend_from_slice(&size.to_le_bytes());
            for (off, value) in *recs {
                // IMAGE_DVRT_ARM64X_FIXUP_RECORD: Offset:12, Type:2 (1 = value), Size:2 (2 = 4 bytes)
                relocs.extend_from_slice(&(off | 1 << 12 | 2 << 14).to_le_bytes());
                relocs.extend_from_slice(&value.to_le_bytes());
            }
        }
        let mut t = Vec::new();
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(&(12 + relocs.len() as u32).to_le_bytes());
        t.extend_from_slice(&SYMBOL_ARM64X.to_le_bytes());
        t.extend_from_slice(&(relocs.len() as u32).to_le_bytes());
        t.extend_from_slice(&relocs);
        b[0x100..0x100 + t.len()].copy_from_slice(&t);
        testpe::build(true, true, &[(dir::LOAD_CONFIG, 0x1000, 0x100)], &b)
    }

    #[test]
    fn reads_value_relocations() {
        let bytes = image(&[(0, &[(0x44, 0x8664)])]);
        let pe = Pe::parse(&bytes).unwrap();
        assert_eq!(
            values(&pe),
            [Value {
                rva: 0x44,
                size: 4,
                value: 0x8664
            }]
        );
    }

    /// A page RVA plus a record offset past 4 GiB stops the parse: it never wraps to a low RVA
    /// (0xffff_fff0 + 0x54 would name 0x44, the machine field the EC view takes).
    #[test]
    fn page_plus_offset_never_wraps() {
        let bytes = image(&[(0, &[(0x48, 1)]), (0xffff_fff0, &[(0x54, 0x8664)])]);
        let pe = Pe::parse(&bytes).unwrap();
        assert_eq!(
            values(&pe),
            [Value {
                rva: 0x48,
                size: 4,
                value: 1
            }]
        );
        let bytes = image(&[(u32::MAX, &[(0xfff, 2)])]);
        assert!(values(&Pe::parse(&bytes).unwrap()).is_empty());
    }

    /// A load configuration directory at the top of the RVA space reads nothing (no wrap of
    /// its DVRT field offsets).
    #[test]
    fn load_config_at_top_of_rva_space() {
        let mut bytes = image(&[(0, &[(0x44, 0x8664)])]);
        let pe = Pe::parse(&bytes).unwrap();
        assert_eq!(values(&pe).len(), 1);
        let lfanew = 0x40;
        let dd = lfanew + 24 + 112 + dir::LOAD_CONFIG * 8;
        bytes[dd..dd + 4].copy_from_slice(&(u32::MAX - 0x10).to_le_bytes());
        assert!(values(&Pe::parse(&bytes).unwrap()).is_empty());
    }
}
