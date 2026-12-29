//! ISO/IEC 13818-2 Annex B variable-length code tables (B-1 to B-4, B-9 to B-15), the scan
//! orders (7.3), the default quantiser matrix (6.3.11) and the non-linear quantiser scale
//! (Table 7-6), written from the specification's tables. Codes are listed as bit strings without
//! the sign bit; [Vlc] builds a direct lookup table from them at first use.

use std::sync::OnceLock;

/// A prefix code decoded through one lookup of bits bits: each entry holds the value and the
/// code length (0: not a valid code).
pub struct Vlc {
    pub bits: u32,
    table: Vec<(i16, u8)>,
}

impl Vlc {
    pub fn build(codes: &[(&str, i16)]) -> Vlc {
        let parsed: Vec<(u32, u32, i16)> = codes
            .iter()
            .map(|&(s, v)| {
                let (mut code, mut len) = (0u32, 0u32);
                for c in s.bytes().filter(|c| *c != b' ') {
                    code = code << 1 | (c - b'0') as u32;
                    len += 1;
                }
                (code, len, v)
            })
            .collect();
        let bits = parsed.iter().map(|p| p.1).max().unwrap_or(1);
        let mut table = vec![(0i16, 0u8); 1 << bits];
        for &(code, len, v) in &parsed {
            let shift = bits - len;
            let base = (code << shift) as usize;
            for e in &mut table[base..base + (1usize << shift)] {
                debug_assert_eq!(e.1, 0, "overlapping code");
                *e = (v, len as u8);
            }
        }
        Vlc { bits, table }
    }

    /// The entry for the next bits bits of the stream (MSB first).
    #[inline]
    pub fn lookup(&self, peek: u32) -> (i16, u8) {
        self.table[peek as usize]
    }

    /// Sum of 2^-len over the codes (1.0 for a complete code); the tests check it.
    #[cfg(test)]
    pub fn kraft(codes: &[(&str, i16)], extra_bits: impl Fn(i16) -> u32) -> f64 {
        codes
            .iter()
            .map(|&(s, v)| {
                let len = s.bytes().filter(|c| *c != b' ').count() as i32 + extra_bits(v) as i32;
                2f64.powi(-len)
            })
            .sum()
    }
}

/// Table B-1 macroblock_address_increment; 34 is macroblock_escape.
pub const MBA_ESCAPE: i16 = 34;
pub const MBA: &[(&str, i16)] = &[
    ("1", 1),
    ("011", 2),
    ("010", 3),
    ("0011", 4),
    ("0010", 5),
    ("0001 1", 6),
    ("0001 0", 7),
    ("0000 111", 8),
    ("0000 110", 9),
    ("0000 1011", 10),
    ("0000 1010", 11),
    ("0000 1001", 12),
    ("0000 1000", 13),
    ("0000 0111", 14),
    ("0000 0110", 15),
    ("0000 0101 11", 16),
    ("0000 0101 10", 17),
    ("0000 0101 01", 18),
    ("0000 0101 00", 19),
    ("0000 0100 11", 20),
    ("0000 0100 10", 21),
    ("0000 0100 011", 22),
    ("0000 0100 010", 23),
    ("0000 0100 001", 24),
    ("0000 0100 000", 25),
    ("0000 0011 111", 26),
    ("0000 0011 110", 27),
    ("0000 0011 101", 28),
    ("0000 0011 100", 29),
    ("0000 0011 011", 30),
    ("0000 0011 010", 31),
    ("0000 0011 001", 32),
    ("0000 0011 000", 33),
    ("0000 0001 000", MBA_ESCAPE),
];

/// macroblock_type flags.
pub const MB_QUANT: i16 = 1;
pub const MB_FWD: i16 = 2;
pub const MB_BWD: i16 = 4;
pub const MB_PATTERN: i16 = 8;
pub const MB_INTRA: i16 = 16;

/// Table B-2 (I pictures).
pub const MBTYPE_I: &[(&str, i16)] = &[("1", MB_INTRA), ("01", MB_INTRA | MB_QUANT)];
/// Table B-3 (P pictures).
pub const MBTYPE_P: &[(&str, i16)] = &[
    ("1", MB_FWD | MB_PATTERN),
    ("01", MB_PATTERN),
    ("001", MB_FWD),
    ("0001 1", MB_INTRA),
    ("0001 0", MB_QUANT | MB_FWD | MB_PATTERN),
    ("0000 1", MB_QUANT | MB_PATTERN),
    ("0000 01", MB_QUANT | MB_INTRA),
];
/// Table B-4 (B pictures).
pub const MBTYPE_B: &[(&str, i16)] = &[
    ("10", MB_FWD | MB_BWD),
    ("11", MB_FWD | MB_BWD | MB_PATTERN),
    ("010", MB_BWD),
    ("011", MB_BWD | MB_PATTERN),
    ("0010", MB_FWD),
    ("0011", MB_FWD | MB_PATTERN),
    ("0001 1", MB_INTRA),
    ("0001 0", MB_QUANT | MB_FWD | MB_BWD | MB_PATTERN),
    ("0000 11", MB_QUANT | MB_FWD | MB_PATTERN),
    ("0000 10", MB_QUANT | MB_BWD | MB_PATTERN),
    ("0000 01", MB_QUANT | MB_INTRA),
];

/// Table B-9 coded_block_pattern ("0000 0000 1" is cbp 0, legal only with 4:2:2/4:4:4).
pub const CBP: &[(&str, i16)] = &[
    ("111", 60),
    ("1101", 4),
    ("1100", 8),
    ("1011", 16),
    ("1010", 32),
    ("1001 1", 12),
    ("1001 0", 48),
    ("1000 1", 20),
    ("1000 0", 40),
    ("0111 1", 28),
    ("0111 0", 44),
    ("0110 1", 52),
    ("0110 0", 56),
    ("0101 1", 1),
    ("0101 0", 61),
    ("0100 1", 2),
    ("0100 0", 62),
    ("0011 11", 24),
    ("0011 10", 36),
    ("0011 01", 3),
    ("0011 00", 63),
    ("0010 111", 5),
    ("0010 110", 9),
    ("0010 101", 17),
    ("0010 100", 33),
    ("0010 011", 6),
    ("0010 010", 10),
    ("0010 001", 18),
    ("0010 000", 34),
    ("0001 1111", 7),
    ("0001 1110", 11),
    ("0001 1101", 19),
    ("0001 1100", 35),
    ("0001 1011", 13),
    ("0001 1010", 49),
    ("0001 1001", 21),
    ("0001 1000", 41),
    ("0001 0111", 14),
    ("0001 0110", 50),
    ("0001 0101", 22),
    ("0001 0100", 42),
    ("0001 0011", 15),
    ("0001 0010", 51),
    ("0001 0001", 23),
    ("0001 0000", 43),
    ("0000 1111", 25),
    ("0000 1110", 37),
    ("0000 1101", 26),
    ("0000 1100", 38),
    ("0000 1011", 29),
    ("0000 1010", 45),
    ("0000 1001", 53),
    ("0000 1000", 57),
    ("0000 0111", 30),
    ("0000 0110", 46),
    ("0000 0101", 54),
    ("0000 0100", 58),
    ("0000 0011 1", 31),
    ("0000 0011 0", 47),
    ("0000 0010 1", 55),
    ("0000 0010 0", 59),
    ("0000 0001 1", 27),
    ("0000 0001 0", 39),
    ("0000 0000 1", 0),
];

/// Table B-10 motion_code magnitudes (a sign bit follows every non-zero code).
pub const MOTION: &[(&str, i16)] = &[
    ("1", 0),
    ("01", 1),
    ("001", 2),
    ("0001", 3),
    ("0000 11", 4),
    ("0000 101", 5),
    ("0000 100", 6),
    ("0000 011", 7),
    ("0000 0101 1", 8),
    ("0000 0101 0", 9),
    ("0000 0100 1", 10),
    ("0000 0100 01", 11),
    ("0000 0100 00", 12),
    ("0000 0011 11", 13),
    ("0000 0011 10", 14),
    ("0000 0011 01", 15),
    ("0000 0011 00", 16),
];

/// Table B-12 dct_dc_size_luminance.
pub const DC_LUMA: &[(&str, i16)] = &[
    ("100", 0),
    ("00", 1),
    ("01", 2),
    ("101", 3),
    ("110", 4),
    ("1110", 5),
    ("1111 0", 6),
    ("1111 10", 7),
    ("1111 110", 8),
    ("1111 1110", 9),
    ("1111 1111 0", 10),
    ("1111 1111 1", 11),
];

/// Table B-13 dct_dc_size_chrominance.
pub const DC_CHROMA: &[(&str, i16)] = &[
    ("00", 0),
    ("01", 1),
    ("10", 2),
    ("110", 3),
    ("1110", 4),
    ("1111 0", 5),
    ("1111 10", 6),
    ("1111 110", 7),
    ("1111 1110", 8),
    ("1111 1111 0", 9),
    ("1111 1111 10", 10),
    ("1111 1111 11", 11),
];

/// DCT coefficient entries: run << 8 | level, or these.
pub const EOB: i16 = -1;
pub const ESCAPE: i16 = -2;

const fn rl(run: i16, level: i16) -> i16 {
    run << 8 | level
}

/// The codes Tables B-14 and B-15 share (14 to 16 bits plus sign).
const DCT_LONG: &[(&str, i16)] = &[
    ("0000 0000 0111 11", rl(0, 16)),
    ("0000 0000 0111 10", rl(0, 17)),
    ("0000 0000 0111 01", rl(0, 18)),
    ("0000 0000 0111 00", rl(0, 19)),
    ("0000 0000 0110 11", rl(0, 20)),
    ("0000 0000 0110 10", rl(0, 21)),
    ("0000 0000 0110 01", rl(0, 22)),
    ("0000 0000 0110 00", rl(0, 23)),
    ("0000 0000 0101 11", rl(0, 24)),
    ("0000 0000 0101 10", rl(0, 25)),
    ("0000 0000 0101 01", rl(0, 26)),
    ("0000 0000 0101 00", rl(0, 27)),
    ("0000 0000 0100 11", rl(0, 28)),
    ("0000 0000 0100 10", rl(0, 29)),
    ("0000 0000 0100 01", rl(0, 30)),
    ("0000 0000 0100 00", rl(0, 31)),
    ("0000 0000 0011 000", rl(0, 32)),
    ("0000 0000 0010 111", rl(0, 33)),
    ("0000 0000 0010 110", rl(0, 34)),
    ("0000 0000 0010 101", rl(0, 35)),
    ("0000 0000 0010 100", rl(0, 36)),
    ("0000 0000 0010 011", rl(0, 37)),
    ("0000 0000 0010 010", rl(0, 38)),
    ("0000 0000 0010 001", rl(0, 39)),
    ("0000 0000 0010 000", rl(0, 40)),
    ("0000 0000 0011 111", rl(1, 8)),
    ("0000 0000 0011 110", rl(1, 9)),
    ("0000 0000 0011 101", rl(1, 10)),
    ("0000 0000 0011 100", rl(1, 11)),
    ("0000 0000 0011 011", rl(1, 12)),
    ("0000 0000 0011 010", rl(1, 13)),
    ("0000 0000 0011 001", rl(1, 14)),
    ("0000 0000 0001 0011", rl(1, 15)),
    ("0000 0000 0001 0010", rl(1, 16)),
    ("0000 0000 0001 0001", rl(1, 17)),
    ("0000 0000 0001 0000", rl(1, 18)),
    ("0000 0000 0001 0100", rl(6, 3)),
    ("0000 0000 0001 1010", rl(11, 2)),
    ("0000 0000 0001 1001", rl(12, 2)),
    ("0000 0000 0001 1000", rl(13, 2)),
    ("0000 0000 0001 0111", rl(14, 2)),
    ("0000 0000 0001 0110", rl(15, 2)),
    ("0000 0000 0001 0101", rl(16, 2)),
    ("0000 0000 0001 1111", rl(27, 1)),
    ("0000 0000 0001 1110", rl(28, 1)),
    ("0000 0000 0001 1101", rl(29, 1)),
    ("0000 0000 0001 1100", rl(30, 1)),
    ("0000 0000 0001 1011", rl(31, 1)),
];

/// The codes of Table B-14 that differ from B-15, for coefficients after the first ("11" is
/// run 0 level 1; the first coefficient of a non-intra block reads "1s" instead).
const DCT_ZERO: &[(&str, i16)] = &[
    ("10", EOB),
    ("11", rl(0, 1)),
    ("011", rl(1, 1)),
    ("0100", rl(0, 2)),
    ("0101", rl(2, 1)),
    ("0010 1", rl(0, 3)),
    ("0011 1", rl(3, 1)),
    ("0011 0", rl(4, 1)),
    ("0001 10", rl(1, 2)),
    ("0001 11", rl(5, 1)),
    ("0001 01", rl(6, 1)),
    ("0001 00", rl(7, 1)),
    ("0000 110", rl(0, 4)),
    ("0000 100", rl(2, 2)),
    ("0000 111", rl(8, 1)),
    ("0000 101", rl(9, 1)),
    ("0000 01", ESCAPE),
    ("0010 0110", rl(0, 5)),
    ("0010 0001", rl(0, 6)),
    ("0010 0101", rl(1, 3)),
    ("0010 0100", rl(3, 2)),
    ("0010 0111", rl(10, 1)),
    ("0010 0011", rl(11, 1)),
    ("0010 0010", rl(12, 1)),
    ("0010 0000", rl(13, 1)),
    ("0000 0010 10", rl(0, 7)),
    ("0000 0011 00", rl(1, 4)),
    ("0000 0010 11", rl(2, 3)),
    ("0000 0011 11", rl(4, 2)),
    ("0000 0010 01", rl(5, 2)),
    ("0000 0011 10", rl(14, 1)),
    ("0000 0011 01", rl(15, 1)),
    ("0000 0010 00", rl(16, 1)),
    ("0000 0001 1101", rl(0, 8)),
    ("0000 0001 1000", rl(0, 9)),
    ("0000 0001 0011", rl(0, 10)),
    ("0000 0001 0000", rl(0, 11)),
    ("0000 0001 1011", rl(1, 5)),
    ("0000 0001 0100", rl(2, 4)),
    ("0000 0001 1100", rl(3, 3)),
    ("0000 0001 0010", rl(4, 3)),
    ("0000 0001 1110", rl(6, 2)),
    ("0000 0001 0101", rl(7, 2)),
    ("0000 0001 0001", rl(8, 2)),
    ("0000 0001 1111", rl(17, 1)),
    ("0000 0001 1010", rl(18, 1)),
    ("0000 0001 1001", rl(19, 1)),
    ("0000 0001 0111", rl(20, 1)),
    ("0000 0001 0110", rl(21, 1)),
    ("0000 0000 1101 0", rl(0, 12)),
    ("0000 0000 1100 1", rl(0, 13)),
    ("0000 0000 1100 0", rl(0, 14)),
    ("0000 0000 1011 1", rl(0, 15)),
    ("0000 0000 1011 0", rl(1, 6)),
    ("0000 0000 1010 1", rl(1, 7)),
    ("0000 0000 1010 0", rl(2, 5)),
    ("0000 0000 1001 1", rl(3, 4)),
    ("0000 0000 1001 0", rl(5, 3)),
    ("0000 0000 1000 1", rl(9, 2)),
    ("0000 0000 1000 0", rl(10, 2)),
    ("0000 0000 1111 1", rl(22, 1)),
    ("0000 0000 1111 0", rl(23, 1)),
    ("0000 0000 1110 1", rl(24, 1)),
    ("0000 0000 1110 0", rl(25, 1)),
    ("0000 0000 1101 1", rl(26, 1)),
];

/// The codes of Table B-15 (intra_vlc_format 1) that differ from B-14.
const DCT_ONE: &[(&str, i16)] = &[
    ("0110", EOB),
    ("10", rl(0, 1)),
    ("010", rl(1, 1)),
    ("110", rl(0, 2)),
    ("0010 1", rl(2, 1)),
    ("0111", rl(0, 3)),
    ("0011 1", rl(3, 1)),
    ("0001 10", rl(4, 1)),
    ("0011 0", rl(1, 2)),
    ("0001 11", rl(5, 1)),
    ("0000 110", rl(6, 1)),
    ("0000 100", rl(7, 1)),
    ("1110 0", rl(0, 4)),
    ("0000 111", rl(2, 2)),
    ("0000 101", rl(8, 1)),
    ("1111 000", rl(9, 1)),
    ("0000 01", ESCAPE),
    ("1110 1", rl(0, 5)),
    ("0001 01", rl(0, 6)),
    ("1111 001", rl(1, 3)),
    ("0010 0110", rl(3, 2)),
    ("1111 010", rl(10, 1)),
    ("0010 0001", rl(11, 1)),
    ("0010 0101", rl(12, 1)),
    ("0010 0100", rl(13, 1)),
    ("0001 00", rl(0, 7)),
    ("0010 0111", rl(1, 4)),
    ("1111 1100", rl(2, 3)),
    ("1111 1101", rl(4, 2)),
    ("0000 0010 0", rl(5, 2)),
    ("0000 0010 1", rl(14, 1)),
    ("0000 0011 1", rl(15, 1)),
    ("0000 0011 01", rl(16, 1)),
    ("1111 011", rl(0, 8)),
    ("1111 100", rl(0, 9)),
    ("0010 0011", rl(0, 10)),
    ("0010 0010", rl(0, 11)),
    ("0010 0000", rl(1, 5)),
    ("0000 0011 00", rl(2, 4)),
    ("0000 0001 1100", rl(3, 3)),
    ("0000 0001 0010", rl(4, 3)),
    ("0000 0001 1110", rl(6, 2)),
    ("0000 0001 0101", rl(7, 2)),
    ("0000 0001 0001", rl(8, 2)),
    ("0000 0001 1111", rl(17, 1)),
    ("0000 0001 1010", rl(18, 1)),
    ("0000 0001 1001", rl(19, 1)),
    ("0000 0001 0111", rl(20, 1)),
    ("0000 0001 0110", rl(21, 1)),
    ("1111 1010", rl(0, 12)),
    ("1111 1011", rl(0, 13)),
    ("1111 1110", rl(0, 14)),
    ("1111 1111", rl(0, 15)),
    ("0000 0000 1011 0", rl(1, 6)),
    ("0000 0000 1010 1", rl(1, 7)),
    ("0000 0000 1010 0", rl(2, 5)),
    ("0000 0000 1001 1", rl(3, 4)),
    ("0000 0000 1001 0", rl(5, 3)),
    ("0000 0000 1000 1", rl(9, 2)),
    ("0000 0000 1000 0", rl(10, 2)),
    ("0000 0000 1111 1", rl(22, 1)),
    ("0000 0000 1111 0", rl(23, 1)),
    ("0000 0000 1110 1", rl(24, 1)),
    ("0000 0000 1110 0", rl(25, 1)),
    ("0000 0000 1101 1", rl(26, 1)),
];

pub fn dct_codes(one: bool) -> Vec<(&'static str, i16)> {
    let head = if one { DCT_ONE } else { DCT_ZERO };
    head.iter().chain(DCT_LONG).copied().collect()
}

pub struct Tables {
    pub mba: Vlc,
    pub mbtype: [Vlc; 3],
    pub cbp: Vlc,
    pub motion: Vlc,
    pub dc: [Vlc; 2],
    pub dct: [Vlc; 2],
}

pub fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| Tables {
        mba: Vlc::build(MBA),
        mbtype: [
            Vlc::build(MBTYPE_I),
            Vlc::build(MBTYPE_P),
            Vlc::build(MBTYPE_B),
        ],
        cbp: Vlc::build(CBP),
        motion: Vlc::build(MOTION),
        dc: [Vlc::build(DC_LUMA), Vlc::build(DC_CHROMA)],
        dct: [Vlc::build(&dct_codes(false)), Vlc::build(&dct_codes(true))],
    })
}

/// 7.3 zigzag scan: raster index of scan position i.
pub const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// 7.3 alternate scan.
pub const ALTERNATE: [u8; 64] = [
    0, 8, 16, 24, 1, 9, 2, 10, 17, 25, 32, 40, 48, 56, 57, 49, 41, 33, 26, 18, 3, 11, 4, 12, 19,
    27, 34, 42, 50, 58, 35, 43, 51, 59, 20, 28, 5, 13, 6, 14, 21, 29, 36, 44, 52, 60, 37, 45, 53,
    61, 22, 30, 7, 15, 23, 31, 38, 46, 54, 62, 39, 47, 55, 63,
];

/// 6.3.11 default intra quantiser matrix, raster order.
pub const DEFAULT_INTRA: [u8; 64] = [
    8, 16, 19, 22, 26, 27, 29, 34, 16, 16, 22, 24, 27, 29, 34, 37, 19, 22, 26, 27, 29, 34, 34, 38,
    22, 22, 26, 27, 29, 34, 37, 40, 22, 26, 27, 29, 32, 35, 40, 48, 26, 27, 29, 32, 35, 40, 48, 58,
    26, 27, 29, 34, 38, 46, 56, 69, 27, 29, 35, 38, 46, 56, 69, 83,
];

/// Table 7-6 quantiser_scale for q_scale_type 1 (index: quantiser_scale_code).
pub const NONLINEAR_Q: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 18, 20, 22, 24, 28, 32, 36, 40, 44, 48, 52, 56, 64,
    72, 80, 88, 96, 104, 112,
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Kraft sum of a table (a signed entry stands for two codes one bit longer: same weight).
    fn kraft(codes: &[(&str, i16)]) -> f64 {
        Vlc::build(codes);
        Vlc::kraft(codes, |_| 0)
    }

    #[test]
    fn codes_are_prefix_free_and_complete() {
        let r = [
            ("mba", kraft(MBA)),
            ("i", kraft(MBTYPE_I)),
            ("p", kraft(MBTYPE_P)),
            ("b", kraft(MBTYPE_B)),
            ("cbp", kraft(CBP)),
            ("motion", kraft(MOTION)),
            ("dcl", kraft(DC_LUMA)),
            ("dcc", kraft(DC_CHROMA)),
            ("dct0", kraft(&dct_codes(false))),
            ("dct1", kraft(&dct_codes(true))),
        ];
        // unused: B-1 0000 0000, 0000 0010 xxx and 0000 0001 001..111 (stuffing); B-2 00;
        // B-3/B-4 0000 00; B-9 0000 0000 0; B-10 0000 0000-0010; B-14 0000 0000 0000; B-15
        // also the four 13-bit and six 12-bit codes its shorter codes replace
        let unused = [736, 16384, 1024, 1024, 128, 768, 0, 0, 16, 144];
        for ((n, k), u) in r.iter().zip(unused) {
            assert_eq!(((1.0 - k) * 65536.0).round() as i32, u, "{n}");
        }
    }

    #[test]
    fn scans_are_permutations() {
        for s in [ZIGZAG, ALTERNATE] {
            let mut seen = [false; 64];
            for &i in &s {
                assert!(!seen[i as usize]);
                seen[i as usize] = true;
            }
        }
        let cbp: std::collections::HashSet<i16> = CBP.iter().map(|c| c.1).collect();
        assert_eq!(cbp.len(), 64);
    }
}
