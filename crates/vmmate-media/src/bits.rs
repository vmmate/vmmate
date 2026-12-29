//! Bit-level reading of H.264 syntax (ITU-T H.264 §7.2: u(n), ue(v), se(v)) over an RBSP, i.e. a
//! NAL unit payload with its emulation-prevention bytes removed (§7.4.1).

/// Why a syntax structure could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitError {
    /// The structure ran past the end of its NAL unit.
    Eof,
    /// A value outside its legal range (named after the syntax element).
    Range(&'static str),
    /// A legal stream that this decoder does not handle (named).
    Unsupported(&'static str),
}

impl std::fmt::Display for BitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BitError::Eof => write!(f, "truncated syntax structure"),
            BitError::Range(s) => write!(f, "{s} out of range"),
            BitError::Unsupported(s) => write!(f, "unsupported: {s}"),
        }
    }
}

pub type Result<T> = std::result::Result<T, BitError>;

/// The RBSP of a NAL unit payload: every `00 00 03` loses its `03` (§7.4.1: an
/// emulation_prevention_three_byte follows two zero bytes).
pub fn rbsp(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0usize;
    for &b in payload {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// MSB-first bit reader.
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize, // in bits
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    pub fn bits_left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    /// u(1).
    pub fn flag(&mut self) -> Result<bool> {
        Ok(self.u(1)? != 0)
    }

    /// u(n), n <= 32.
    pub fn u(&mut self, n: u32) -> Result<u32> {
        debug_assert!(n <= 32);
        if n == 0 {
            return Ok(0);
        }
        if self.bits_left() < n as usize {
            return Err(BitError::Eof);
        }
        let mut v: u64 = 0;
        for _ in 0..n {
            let byte = self.data[self.pos / 8];
            let bit = (byte >> (7 - (self.pos % 8))) & 1;
            v = (v << 1) | bit as u64;
            self.pos += 1;
        }
        Ok(v as u32)
    }

    /// ue(v): Exp-Golomb, up to 32 leading zeros (values up to 2^32 - 2).
    pub fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0u32;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return Err(BitError::Range("exp-golomb code"));
            }
        }
        let rest = self.u(zeros)? as u64;
        let v = (1u64 << zeros) - 1 + rest;
        u32::try_from(v).map_err(|_| BitError::Range("exp-golomb code"))
    }

    /// se(v): signed Exp-Golomb (§9.1.1: k -> (-1)^(k+1) * Ceil(k / 2)).
    pub fn se(&mut self) -> Result<i32> {
        let k = self.ue()? as i64;
        let v = if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) };
        i32::try_from(v).map_err(|_| BitError::Range("signed exp-golomb code"))
    }

    /// ue(v) that must not exceed `max`.
    pub fn ue_max(&mut self, max: u32, what: &'static str) -> Result<u32> {
        let v = self.ue()?;
        if v > max {
            Err(BitError::Range(what))
        } else {
            Ok(v)
        }
    }

    /// se(v) that must lie in `lo..=hi`.
    pub fn se_range(&mut self, lo: i32, hi: i32, what: &'static str) -> Result<i32> {
        let v = self.se()?;
        if v < lo || v > hi {
            Err(BitError::Range(what))
        } else {
            Ok(v)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emulation_prevention_removed() {
        assert_eq!(
            rbsp(&[0, 0, 3, 1, 0, 0, 3, 0, 3]),
            vec![0, 0, 1, 0, 0, 0, 3]
        );
        assert_eq!(rbsp(&[0, 3, 0, 0, 3]), vec![0, 3, 0, 0]);
    }

    #[test]
    fn exp_golomb() {
        // 1 | 010 | 011 | 00100 | 00101 -> ue 0,1,2,3,4
        let data = [0b1010_0110, 0b0100_0010, 0b1000_0000];
        let mut r = BitReader::new(&data);
        assert_eq!(r.ue().unwrap(), 0);
        assert_eq!(r.ue().unwrap(), 1);
        assert_eq!(r.ue().unwrap(), 2);
        assert_eq!(r.ue().unwrap(), 3);
        assert_eq!(r.ue().unwrap(), 4);
        // se: 1 -> 0, 010 -> 1, 011 -> -1, 00100 -> 2, 00101 -> -2
        let mut r = BitReader::new(&data);
        assert_eq!(r.se().unwrap(), 0);
        assert_eq!(r.se().unwrap(), 1);
        assert_eq!(r.se().unwrap(), -1);
        assert_eq!(r.se().unwrap(), 2);
        assert_eq!(r.se().unwrap(), -2);
    }

    #[test]
    fn truncation_is_an_error() {
        let mut r = BitReader::new(&[0x00]);
        assert_eq!(r.ue(), Err(BitError::Eof));
        let mut r = BitReader::new(&[0xff]);
        assert_eq!(r.u(9), Err(BitError::Eof));
        let mut r = BitReader::new(&[0, 0, 0, 0, 0]);
        assert!(r.ue().is_err());
    }
}
