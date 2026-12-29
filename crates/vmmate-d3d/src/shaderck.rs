//! Shader bytecode acceptance (host-testable): D3D11 creates a shader only from a DXBC
//! container whose program is of the requested stage and whose shader model the device's
//! feature level runs (feature level 9.x: `*_4_0_level_9_x` vertex and pixel shaders only;
//! 10.0: models 4.0, no hull/domain; 10.1: up to 4.1; 11.x: up to 5.0).

/// D3D10_SB_PROGRAM_TYPE values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Pixel = 0,
    Vertex = 1,
    Geometry = 2,
    Hull = 3,
    Domain = 4,
    Compute = 5,
}

/// (program type, major, minor, has an Aon9 chunk) of a DXBC container.
pub fn program(code: &[u8]) -> Option<(u32, u32, u32, bool)> {
    // checked: a chunk offset is the app's u32, which wraps `off + 4` on the i686 DLL
    let u32_at = |o: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            code.get(o..o.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    if code.get(..4)? != b"DXBC" {
        return None;
    }
    let total = u32_at(24)? as usize;
    let chunks = u32_at(28)? as usize;
    if total > code.len() || chunks > 64 {
        return None;
    }
    let mut version = None;
    let mut aon9 = false;
    for i in 0..chunks {
        let off = u32_at(32 + 4 * i)? as usize;
        let tag = code.get(off..off.checked_add(4)?)?;
        match tag {
            b"SHDR" | b"SHEX" => version = Some(u32_at(off + 8)?),
            b"Aon9" => aon9 = true,
            _ => {}
        }
    }
    let v = version?;
    Some((v >> 16, (v >> 4) & 0xf, v & 0xf, aon9))
}

/// (program type, major, minor) of a DXIL (Shader Model 6) container: its `DXIL` chunk's
/// program header (the same program type values as DXBC). None for DXBC or malformed input.
pub fn dxil_program(code: &[u8]) -> Option<(u32, u32, u32)> {
    let u32_at = |o: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            code.get(o..o.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    if code.get(..4)? != b"DXBC" {
        return None;
    }
    let total = u32_at(24)? as usize;
    let chunks = u32_at(28)? as usize;
    if total > code.len() || chunks > 64 {
        return None;
    }
    for i in 0..chunks {
        let off = u32_at(32 + 4 * i)? as usize;
        match code.get(off..off.checked_add(4)?)? {
            b"SHDR" | b"SHEX" => return None,
            b"DXIL" => {
                // chunk: tag, size, then the program version (kind << 16 | major << 4 | minor)
                let size = u32_at(off + 4)? as usize;
                if size < 8 || off.checked_add(8)?.checked_add(size)? > code.len() {
                    return None;
                }
                let v = u32_at(off + 8)?;
                return Some((v >> 16, (v >> 4) & 0xf, v & 0xf));
            }
            _ => {}
        }
    }
    None
}

/// Whether a Direct3D 12 pipeline takes `code` as its `stage` shader in DXIL (the D3D11 device
/// under a D3D12 device: Shader Model 6.x of that stage). D3D11 itself never takes DXIL.
pub fn dxil_ok(code: &[u8], stage: Stage) -> bool {
    dxil_program(code).is_some_and(|(ty, major, _)| ty == stage as u32 && major == 6)
}

/// Whether a device of feature `level` (D3D_FEATURE_LEVEL value) creates a `stage` shader
/// from `code`.
pub fn shader_ok(code: &[u8], stage: Stage, level: u32) -> bool {
    let Some((ty, major, minor, aon9)) = program(code) else {
        return false;
    };
    if ty != stage as u32 {
        return false;
    }
    let model = major * 10 + minor;
    if level < 0xa000 {
        return aon9 && model == 40 && matches!(stage, Stage::Vertex | Stage::Pixel);
    }
    let max = match level {
        0xa000 => 40,
        0xa100 => 41,
        _ => 50,
    };
    if model > max {
        return false;
    }
    match stage {
        Stage::Hull | Stage::Domain => level >= 0xb000 && model >= 50,
        _ => model >= 40,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dxbc(version: u32, aon9: bool) -> Vec<u8> {
        let n = 1 + u32::from(aon9);
        let header = 32 + 4 * n as usize;
        let mut v = b"DXBC".to_vec();
        v.extend([0u8; 16]);
        v.extend(1u32.to_le_bytes());
        let total = header + 16 + if aon9 { 8 } else { 0 };
        v.extend((total as u32).to_le_bytes());
        v.extend(n.to_le_bytes());
        v.extend((header as u32).to_le_bytes());
        if aon9 {
            v.extend(((header + 16) as u32).to_le_bytes());
        }
        v.extend(b"SHDR");
        v.extend(8u32.to_le_bytes());
        v.extend(version.to_le_bytes());
        v.extend(0u32.to_le_bytes());
        if aon9 {
            v.extend(b"Aon9");
            v.extend(0u32.to_le_bytes());
        }
        v
    }

    /// App-supplied chunk offsets and sizes near u32::MAX: `off + 4` and `8 + size` wrapped on
    /// the i686 DLL (an overflow panic in debug builds).
    #[test]
    fn huge_chunk_offsets_and_sizes_are_refused() {
        for off in [0xffff_ffffu32, 0xffff_fffd, 0xffff_fffc] {
            let mut v = dxbc(0x0001_0040, false);
            v[32..36].copy_from_slice(&off.to_le_bytes());
            assert_eq!(program(&v), None, "offset {off:#x}");
            assert_eq!(dxil_program(&v), None, "offset {off:#x}");
        }
        let mut v = dxbc(0x0001_0040, false);
        v[36..40].copy_from_slice(b"DXIL");
        for size in [0xffff_fff8u32, 0xffff_ffff] {
            v[40..44].copy_from_slice(&size.to_le_bytes());
            assert_eq!(dxil_program(&v), None, "size {size:#x}");
        }
    }

    #[test]
    fn stages_and_levels() {
        let vs40 = dxbc(0x0001_0040, false);
        let ps40 = dxbc(0x0000_0040, false);
        let ps40_9 = dxbc(0x0000_0040, true);
        let vs41 = dxbc(0x0001_0041, false);
        let gs40 = dxbc(0x0002_0040, false);
        let hs50 = dxbc(0x0003_0050, false);
        assert!(shader_ok(&vs40, Stage::Vertex, 0xb000));
        assert!(!shader_ok(&ps40, Stage::Vertex, 0xb000));
        assert!(!shader_ok(&vs40, Stage::Vertex, 0x9100));
        assert!(shader_ok(&ps40_9, Stage::Pixel, 0x9100));
        assert!(!shader_ok(&vs41, Stage::Vertex, 0xa000));
        assert!(shader_ok(&vs41, Stage::Vertex, 0xa100));
        assert!(!shader_ok(&gs40, Stage::Geometry, 0x9300));
        assert!(shader_ok(&gs40, Stage::Geometry, 0xa000));
        assert!(!shader_ok(&hs50, Stage::Hull, 0xa100));
        assert!(shader_ok(&hs50, Stage::Hull, 0xb000));
        assert!(!shader_ok(b"\\x00\\x02\\xfe\\xff", Stage::Vertex, 0xb000));
    }

    #[test]
    fn dxil_containers_are_told_apart() {
        // header (32) + one offset, then a DXIL chunk with a 6.0 pixel program header
        let mut v = b"DXBC".to_vec();
        v.extend([0u8; 16]);
        v.extend(1u32.to_le_bytes());
        let total = 36 + 8 + 16;
        v.extend((total as u32).to_le_bytes());
        v.extend(1u32.to_le_bytes());
        v.extend(36u32.to_le_bytes());
        v.extend(b"DXIL");
        v.extend(16u32.to_le_bytes());
        v.extend(0x0000_0060u32.to_le_bytes()); // pixel, 6.0
        v.extend([0u8; 12]);
        assert_eq!(dxil_program(&v), Some((0, 6, 0)));
        assert!(dxil_ok(&v, Stage::Pixel));
        assert!(!dxil_ok(&v, Stage::Vertex));
        assert!(
            !shader_ok(&v, Stage::Pixel, 0xb000),
            "D3D11 never takes DXIL"
        );
        // truncated chunk
        assert_eq!(dxil_program(&v[..total - 8]), None);
        assert_eq!(dxil_program(&dxbc(0x50, false)), None);
    }
}
