//! SLID (a GUID in Windows' memory layout) parsing, formatting and name-based ids.

use sha2::{Digest, Sha256};

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Guid {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

impl Guid {
    /// `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}`, braces optional, any hex case.
    pub fn parse(s: &str) -> Option<Guid> {
        let s = s.trim();
        let s = s
            .strip_prefix('{')
            .and_then(|t| t.strip_suffix('}'))
            .unwrap_or(s);
        let b = s.as_bytes();
        if b.len() != 36 || b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' {
            return None;
        }
        let hex: Vec<u8> = b.iter().copied().filter(|&c| c != b'-').collect();
        if hex.len() != 32 {
            return None;
        }
        let mut bytes = [0u8; 16];
        for (i, out) in bytes.iter_mut().enumerate() {
            let hi = (hex[2 * i] as char).to_digit(16)?;
            let lo = (hex[2 * i + 1] as char).to_digit(16)?;
            *out = (hi * 16 + lo) as u8;
        }
        Some(Guid::from_be_bytes(bytes))
    }

    /// The canonical (big-endian text order) bytes.
    pub fn from_be_bytes(b: [u8; 16]) -> Guid {
        Guid {
            d1: u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
            d2: u16::from_be_bytes([b[4], b[5]]),
            d3: u16::from_be_bytes([b[6], b[7]]),
            d4: [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
        }
    }

    /// A name-based id: SHA-256 of `kind` and `data`, with the RFC 9562 version-8 and variant
    /// bits (the same input always gives the same id).
    pub fn named(kind: &[u8], data: &[u8]) -> Guid {
        let mut h = Sha256::new();
        h.update(b"vmmate-sppc\0");
        h.update(kind);
        h.update([0]);
        h.update(data);
        let d = h.finalize();
        let mut b = [0u8; 16];
        b.copy_from_slice(&d[..16]);
        b[6] = (b[6] & 0x0f) | 0x80;
        b[8] = (b[8] & 0x3f) | 0x80;
        Guid::from_be_bytes(b)
    }

    /// Lower-case, no braces (file names).
    pub fn file_stem(&self) -> String {
        format!(
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            self.d1,
            self.d2,
            self.d3,
            self.d4[0],
            self.d4[1],
            self.d4[2],
            self.d4[3],
            self.d4[4],
            self.d4[5],
            self.d4[6],
            self.d4[7]
        )
    }

    /// `{XXXXXXXX-...}` upper-case, as SPP prints SKU ids.
    pub fn braced(&self) -> String {
        format!("{{{}}}", self.file_stem().to_ascii_uppercase())
    }
}
