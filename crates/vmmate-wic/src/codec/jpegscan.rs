// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Whether IJG libjpeg reads a sequential Huffman JPEG's entropy-coded data cleanly: a walk of the
//! scans with no dequantisation or IDCT. libjpeg 9e/9f (Wine 9's bundled copy, CrossOver 26.3's)
//! reads damaged data with warnings and recovers its own way: `jpeg_fill_bit_buffer` stuffs zero
//! bits once a scan's data ends early and later MCUs of the segment stay flat ("Corrupt JPEG data:
//! premature end of data segment"), `jpeg_huff_decode` answers symbol 0 for a code longer than 16
//! bits ("bad Huffman code"), `next_marker` and `finish_pass_huff` discard data bytes left before a
//! marker ("N extraneous bytes before marker"), and `read_restart_marker` resynchronises on a wrong
//! RSTn. zune-jpeg's strict mode refuses some of these and recovers from others differently, so
//! such files are Wine's decoder's (wic-rust.md §5 item 3). A frame header libjpeg does not
//! implement (lossless, hierarchical) or a second one is Wine's too. Progressive and arithmetic
//! files keep their route, but every marker between their scans is judged as libjpeg's
//! read_markers judges it, and every scan header of a progressive Huffman file as libjpeg's
//! start of a pass judges it. Our own code, written from the JPEG spec (ITU T.81 F.2.2) and the
//! behaviour above.
//!
//! Beyond the warnings, values an 8-bit frame cannot hold are Wine's too (DC categories over 11, AC
//! sizes over 10, a DC value outside +-2047, a coefficient past the 64th: libjpeg keeps them in
//! 16-bit coefficients or writes them to coefficient 63, zune-jpeg does not), as is a scan using a
//! table the file never defined (libjpeg substitutes the standard one) and any scan layout libjpeg
//! refuses or reads in a mode zune-jpeg lacks. In libjpeg's single-scan mode Wine reads nothing
//! after the last MCU, so data bytes left there are not counted; the next marker must be the EOI.
//!
//! Bounded: every Huffman code is at least one bit, so each block reads at least two bits and the
//! walk ends at the first bit the data does not hold (work is linear in the file); nothing is
//! allocated (eight tables of fixed size).

/// The file is Wine's decoder's.
struct Wine;

type Walk<T> = Result<T, Wine>;

/// libjpeg's JPEG_MAX_DIMENSION: a larger side fails jpeg_read_header (zune-jpeg takes 65535).
const MAX_SIDE: u16 = 65500;

/// The largest dequantised coefficient an 8-bit encoder can write, with margin: the forward DCT of
/// level-shifted 8-bit samples is at most 1024 in every coefficient (T.81 A.3.3), rounding adds
/// at most half a step. Larger values (a mutated DQT, a value too large for its table) overflow
/// the IDCT, where libjpeg wraps through its range-limit mask and zune-jpeg clamps.
const MAX_DEQUANT: i32 = 2048;

/// A DHT table as defined in the file (class and id are the slot).
#[derive(Clone, Copy)]
struct Raw {
    counts: [u8; 16],
    vals: [u8; 256],
}

/// Codes up to this many bits decode with one lookup (`Table::look`).
const LOOK: u32 = 9;

/// A table ready to decode (jpeg_make_d_derived_tbl's bit-serial form, F.2.2.3): `maxcode[l]` the
/// largest code of length l (-1: none), `valoff[l]` added to a length-l code gives its symbol's
/// index; `look` maps the next `LOOK` bits to (length << 8 | symbol) of a code that short (0:
/// longer).
struct Table<'a> {
    maxcode: [i32; 17],
    valoff: [i32; 17],
    vals: &'a [u8],
    look: [u16; 1 << LOOK],
}

impl Raw {
    /// The table's symbols, or Wine's where libjpeg refuses it (JERR_BAD_HUFF_TABLE: more than 256
    /// codes, a length overflowing its bits, a DC category over 15) or where an 8-bit frame cannot
    /// hold the category (DC over 11, AC sizes over 10): zune-jpeg and libjpeg extend such values
    /// differently.
    fn check(&self, dc: bool) -> Walk<&[u8]> {
        let n: usize = self.counts.iter().map(|&c| usize::from(c)).sum();
        let vals = self.vals.get(..n).ok_or(Wine)?;
        let bad = |&v: &u8| if dc { v > 11 } else { v & 15 > 10 };
        if vals.iter().any(bad) {
            return Err(Wine);
        }
        let mut code = 0i32;
        for (l, &c) in (1..=16).zip(&self.counts) {
            let c = i32::from(c);
            // the codes must fit l bits (the all-ones code of each length is reserved)
            if c > 0 && code + c >= 1 << l {
                return Err(Wine);
            }
            code = (code + c) << 1;
        }
        Ok(vals)
    }

    /// The decoding table (`check`'s refusals are Wine's).
    fn table(&self, dc: bool) -> Walk<Table<'_>> {
        let vals = self.check(dc)?;
        let mut t = Table {
            maxcode: [-1; 17],
            valoff: [0; 17],
            vals,
            look: [0; 1 << LOOK],
        };
        let (mut code, mut p) = (0i32, 0i32);
        for l in 1..=16 {
            let c = i32::from(self.counts[l - 1]);
            if c > 0 {
                t.valoff[l] = p - code;
                if l <= LOOK as usize {
                    let shift = LOOK as usize - l;
                    for (k, &v) in vals[p as usize..(p + c) as usize].iter().enumerate() {
                        let first = (code as usize + k) << shift;
                        t.look[first..first + (1 << shift)].fill((l as u16) << 8 | u16::from(v));
                    }
                }
                code += c;
                p += c;
                t.maxcode[l] = code - 1;
            }
            code <<= 1;
        }
        Ok(t)
    }
}

/// One frame component (SOF order).
#[derive(Clone, Copy, Default)]
struct Comp {
    id: u8,
    h: u8,
    v: u8,
    tq: u8,
}

/// SOF0/SOF1 as libjpeg's get_sof and jdinput's initial_setup accept it.
struct Frame {
    width: u16,
    height: u16,
    comps: [Comp; 4],
    n: usize,
    hmax: u8,
    vmax: u8,
}

/// The entropy-coded data of a scan as libjpeg's bit reader takes it: FF 00 (or FF FF.. 00) is a
/// data byte FF, FF followed by anything else (after fill bytes FF) starts a marker.
struct Bits<'a> {
    b: &'a [u8],
    /// the next byte; at the marker's first FF once `marker`
    pos: usize,
    /// the data bits read ahead, the next one at bit `n - 1`
    acc: u64,
    n: u32,
    /// the data ended (a marker or the end of the file at `pos`)
    marker: bool,
}

impl Bits<'_> {
    fn new(b: &[u8], pos: usize) -> Bits<'_> {
        Bits {
            b,
            pos,
            acc: 0,
            n: 0,
            marker: false,
        }
    }

    /// Reads one data byte into `acc`; false at the end of the data.
    fn byte(&mut self) -> bool {
        if self.marker {
            return false;
        }
        let Some(&c) = self.b.get(self.pos) else {
            self.marker = true;
            return false;
        };
        if c == 0xff {
            let mut q = self.pos + 1;
            while self.b.get(q) == Some(&0xff) {
                q += 1;
            }
            if self.b.get(q) != Some(&0) {
                self.marker = true;
                return false;
            }
            self.pos = q + 1;
        } else {
            self.pos += 1;
        }
        self.acc = self.acc << 8 | u64::from(c);
        self.n += 8;
        true
    }

    /// The next `k` (<= 16) bits, zeroes past the data's end.
    fn peek(&mut self, k: u32) -> u32 {
        if self.n < k {
            while self.n <= 56 && self.byte() {}
        }
        let v = if self.n >= k {
            self.acc >> (self.n - k)
        } else {
            self.acc << (k - self.n)
        };
        (v & ((1 << k) - 1)) as u32
    }

    /// Takes `k` bits; past the segment's data libjpeg warns and stuffs zeroes: Wine's.
    fn take(&mut self, k: u32) -> Walk<()> {
        if k > self.n {
            return Err(Wine);
        }
        self.n -= k;
        Ok(())
    }

    fn bits(&mut self, k: u8) -> Walk<i32> {
        let v = self.peek(u32::from(k));
        self.take(u32::from(k))?;
        Ok(v as i32)
    }

    fn decode(&mut self, t: &Table) -> Walk<u8> {
        let e = t.look[self.peek(LOOK) as usize];
        if e != 0 {
            self.take(u32::from(e >> 8))?;
            return Ok(e as u8);
        }
        let mut code = self.peek(LOOK) as i32;
        self.take(LOOK)?;
        let mut l = LOOK as usize;
        while code > t.maxcode[l] {
            if l == 16 {
                return Err(Wine); // longer than 16 bits: JWRN_HUFF_BAD_CODE
            }
            code = code << 1 | self.bits(1)?;
            l += 1;
        }
        let i = usize::try_from(code + t.valoff[l]).map_err(|_| Wine)?;
        t.vals.get(i).copied().ok_or(Wine)
    }

    /// Where the segment's data ends: the unused bits of the last byte are dropped, a whole data
    /// byte after them is one libjpeg discards with a warning (Wine's); else the marker's index.
    fn end(&mut self) -> Walk<usize> {
        if self.n >= 8 || self.byte() || self.pos >= self.b.len() {
            return Err(Wine);
        }
        Ok(self.pos)
    }

    /// Where the next marker starts, data bytes before it skipped (the end of libjpeg's
    /// single-scan mode, which reads nothing after the last MCU); Wine's at the end of the file.
    fn skip(&mut self) -> Walk<usize> {
        self.n = 0;
        while self.byte() {
            self.n = 0;
        }
        if self.pos >= self.b.len() {
            return Err(Wine);
        }
        Ok(self.pos)
    }
}

/// The marker starting at `i` (FF, fill bytes FF allowed): its code and the index after it.
fn marker(b: &[u8], i: usize) -> Walk<(u8, usize)> {
    if b.get(i) != Some(&0xff) {
        return Err(Wine);
    }
    let mut j = i + 1;
    while *b.get(j).ok_or(Wine)? == 0xff {
        j += 1;
    }
    Ok((b[j], j + 1))
}

/// The segment whose length field is at `i`: its data (after the length).
fn segment(b: &[u8], i: usize) -> Walk<&[u8]> {
    let len = usize::from(u16::from_be_bytes([
        *b.get(i).ok_or(Wine)?,
        *b.get(i + 1).ok_or(Wine)?,
    ]));
    if len < 2 {
        return Err(Wine);
    }
    b.get(i + 2..i + len).ok_or(Wine)
}

struct State {
    frame: Option<Frame>,
    /// DC tables 0..3, then AC tables 0..3
    tables: [Option<Raw>; 8],
    /// quantisation tables 0..3 (zigzag order, as in the DQT)
    quant: [Option<[u16; 64]>; 4],
    restart: u16,
}

impl State {
    /// A segment before or between scans; Ok(false): not a sequential Huffman frame (its route
    /// stays).
    fn segment(&mut self, m: u8, seg: &[u8]) -> Walk<bool> {
        match m {
            0xc0 | 0xc1 => {
                if self.frame.is_some() {
                    return Err(Wine);
                }
                self.frame = Some(sof(seg)?);
            }
            0xc2 | 0xc9 | 0xca => return Ok(false),
            _ => self.tables(m, seg)?,
        }
        Ok(true)
    }

    /// DHT, DQT and DRI (get_dht, get_dqt, get_dri); other segments change nothing here.
    fn tables(&mut self, m: u8, seg: &[u8]) -> Walk<()> {
        match m {
            0xc4 => self.dht(seg),
            0xdb => self.dqt(seg),
            0xdd => {
                let [a, b] = seg else {
                    return Err(Wine);
                };
                self.restart = u16::from_be_bytes([*a, *b]);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// get_dht: tables until fewer than 17 bytes are left, which must be none.
    fn dht(&mut self, mut seg: &[u8]) -> Walk<()> {
        while seg.len() > 16 {
            let class = seg[0];
            let counts: [u8; 16] = seg[1..17].try_into().map_err(|_| Wine)?;
            let n: usize = counts.iter().map(|&c| usize::from(c)).sum();
            let vals = seg.get(17..17 + n).filter(|_| n <= 256).ok_or(Wine)?;
            let slot = match class {
                0..=3 => usize::from(class),
                0x10..=0x13 => usize::from(class - 0x10) + 4,
                _ => return Err(Wine),
            };
            let mut raw = Raw {
                counts,
                vals: [0; 256],
            };
            raw.vals[..n].copy_from_slice(vals);
            self.tables[slot] = Some(raw);
            seg = &seg[17 + n..];
        }
        if seg.is_empty() { Ok(()) } else { Err(Wine) }
    }

    /// get_dqt: whole tables of 8- or 16-bit steps (IJG 9 also takes short ones, zune-jpeg not).
    fn dqt(&mut self, mut seg: &[u8]) -> Walk<()> {
        while let [pq_tq, rest @ ..] = seg {
            let (wide, tq) = (pq_tq >> 4, usize::from(pq_tq & 15));
            let n = if wide == 0 { 64 } else { 128 };
            if wide > 1 || tq > 3 || rest.len() < n {
                return Err(Wine);
            }
            let mut q = [0u16; 64];
            for (k, v) in q.iter_mut().enumerate() {
                *v = if wide == 0 {
                    u16::from(rest[k])
                } else {
                    u16::from_be_bytes([rest[2 * k], rest[2 * k + 1]])
                };
            }
            self.quant[tq] = Some(q);
            seg = &rest[n..];
        }
        Ok(())
    }
}

fn sof(seg: &[u8]) -> Walk<Frame> {
    let [p, h0, h1, w0, w1, n, list @ ..] = seg else {
        return Err(Wine);
    };
    let (height, width, n) = (
        u16::from_be_bytes([*h0, *h1]),
        u16::from_be_bytes([*w0, *w1]),
        usize::from(*n),
    );
    if *p != 8 || !(1..=4).contains(&n) || list.len() != 3 * n {
        return Err(Wine);
    }
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return Err(Wine);
    }
    let mut f = Frame {
        width,
        height,
        comps: [Comp::default(); 4],
        n,
        hmax: 1,
        vmax: 1,
    };
    for (k, c) in list.as_chunks::<3>().0.iter().enumerate() {
        let (h, v) = (c[1] >> 4, c[1] & 15);
        if !(1..=4).contains(&h)
            || !(1..=4).contains(&v)
            || f.comps[..k].iter().any(|o| o.id == c[0])
        {
            return Err(Wine);
        }
        if c[2] > 3 {
            return Err(Wine);
        }
        f.comps[k] = Comp {
            id: c[0],
            h,
            v,
            tq: c[2],
        };
        f.hmax = f.hmax.max(h);
        f.vmax = f.vmax.max(v);
    }
    Ok(f)
}

/// Whether `b` (a JPEG) is Wine's decoder's because libjpeg would refuse a marker or read its
/// entropy-coded data with a warning or a recovery (module docs). False for a clean walk; for a
/// progressive or arithmetic file only its markers are judged (its route is decided elsewhere).
#[must_use]
pub fn wines(b: &[u8]) -> bool {
    walk(b).is_err()
}

fn walk(b: &[u8]) -> Walk<()> {
    if !b.starts_with(&[0xff, 0xd8]) {
        return Err(Wine);
    }
    let mut st = State {
        frame: None,
        tables: [None; 8],
        quant: [None; 4],
        restart: 0,
    };
    let mut i = 2;
    let mut sequential = true;
    let mut saw_sof = false;
    let mut progressive = None;
    loop {
        let (m, j) = marker(b, i)?;
        i = j;
        match m {
            0xda => break,
            // read_markers: SOF3, SOF5-7, SOF11 and SOF13-15 are JERR_SOF_UNSUPPORTED wherever they stand,
            // and get_sof fails a second frame header of any type (JERR_SOF_DUPLICATE). zune-jpeg skips
            // an SOF type it does not take and decodes the next one (wic seed 7 case 8941: an SOF13
            // before the SOF0, Wine E_FAIL at create, zune-jpeg a 37x23 frame).
            0xc3 | 0xc5..=0xc7 | 0xcb | 0xcd..=0xcf => return Err(Wine),
            0xc0..=0xc2 | 0xc9 | 0xca if saw_sof => return Err(Wine),
            0xc0..=0xc2 | 0xc9 | 0xca => saw_sof = true,
            0xd0..=0xd7 | 0x01 => continue,
            0x00 | 0xd8 | 0xd9 => return Err(Wine),
            // read_markers' default: DHP, EXP, RESn and the JPGn markers (ITU T.81 Table B.1:
            // FF02-FFBF reserved; FFF0-FFFD are JPG0-JPG13) are fatal (JERR_UNKNOWN_MARKER), as is
            // JPG=FFC8 (JERR_SOF_UNSUPPORTED), whatever the frame type
            0x02..=0xbf | 0xc8 | 0xde | 0xdf | 0xf0..=0xfd => return Err(Wine),
            _ => {}
        }
        let seg = segment(b, i)?;
        if sequential {
            sequential = st.segment(m, seg)?;
        } else {
            st.tables(m, seg)?;
        }
        if m == 0xc2 {
            progressive = Some(seg);
        }
        i += 2 + seg.len();
    }
    if !sequential {
        return between_scans(b, i, &mut st, progressive);
    }
    let f = st.frame.take().ok_or(Wine)?;
    let mut seen = [false; 4];
    let mut first = true;
    loop {
        // i: the SOS segment's length field
        let seg = segment(b, i)?;
        let (single, mut i2) = scan(b, i + 2 + seg.len(), seg, &f, &st, &mut seen, first)?;
        first = false;
        loop {
            let (m, j) = marker(b, i2)?;
            match m {
                0xd9 if seen[..f.n].iter().all(|&s| s) => return Ok(()),
                0xda if !single => {
                    i = j;
                    break;
                }
                0xc4 | 0xdb | 0xdd | 0xfe | 0xe1..=0xef if !single => {
                    let seg = segment(b, j)?;
                    if !st.segment(m, seg)? {
                        return Err(Wine);
                    }
                    i2 = j + 2 + seg.len();
                }
                _ => return Err(Wine),
            }
        }
    }
}

/// The markers between the scans of a file the walk does not decode (progressive, arithmetic), from
/// `i`, the first SOS segment's length field, to the EOI, and for a progressive Huffman frame
/// (`progressive`, its SOF2 data) every scan header (`progressive_sos`). libjpeg reads every scan
/// of a progressive file in jpeg_start_decompress, which Wine calls at create, and read_markers
/// judges each marker there as before the first SOS: any frame header (a second one,
/// JERR_SOF_DUPLICATE, or a type it does not implement), a second SOI and every marker outside its
/// table (JERR_UNKNOWN_MARKER) are fatal, while zune-jpeg's progressive loop skips a marker it does
/// not know by its length. DNL and JPG8, which read_markers passes, are Wine's
/// here (rare, and safe). DHT, DQT and DRI are judged as before the first SOS. A single-scan
/// arithmetic file is not read past its scan, but zune-jpeg refuses arithmetic files first, so
/// their answer here does not route them. Each scan's data is skipped to the first marker that is
/// not RSTn or a stuffed 00; next_marker only warns about data bytes before it. Linear: every step
/// moves forward.
fn between_scans(b: &[u8], mut i: usize, st: &mut State, progressive: Option<&[u8]>) -> Walk<()> {
    let mut latched = 0u16;
    loop {
        let sos = segment(b, i)?;
        if let Some(sof) = progressive {
            progressive_sos(sos, sof, st, &mut latched)?;
        }
        let mut k = i + 2 + sos.len();
        loop {
            let p = k + b
                .get(k..)
                .ok_or(Wine)?
                .iter()
                .position(|&x| x == 0xff)
                .ok_or(Wine)?;
            let q = p
                + 1
                + b.get(p + 1..)
                    .ok_or(Wine)?
                    .iter()
                    .position(|&x| x != 0xff)
                    .ok_or(Wine)?;
            if matches!(b[q], 0x00 | 0xd0..=0xd7) {
                k = q + 1;
            } else {
                k = p;
                break;
            }
        }
        loop {
            let (m, j) = marker(b, k)?;
            match m {
                0xd9 => return Ok(()),
                0xda => {
                    i = j;
                    break;
                }
                0xd0..=0xd7 | 0x01 => k = j,
                0xc4 | 0xdb | 0xdd => {
                    let seg = segment(b, j)?;
                    st.tables(m, seg)?;
                    k = j + 2 + seg.len();
                }
                0xcc | 0xe0..=0xef | 0xfe => k = j + 2 + segment(b, j)?.len(),
                _ => return Err(Wine),
            }
        }
    }
}

/// A scan header (`sos`, the SOS data) of a progressive Huffman frame (`sof`, its SOF2 data) as
/// libjpeg takes it at the start of the scan's pass, else Wine's: get_sos (one to four components,
/// the length, ids the frame has; a pseudo SOS without components and an id twice in one scan,
/// which get_sos renames, are Wine's too), start_pass_huff_decoder's JERR_BAD_PROGRESSION (Ss 0
/// needs Se 0, else Ss <= Se <= 63 with one component; a refinement needs Al = Ah - 1; Al at most
/// 13) and its tables (a DC first scan's DC table and an AC scan's AC table: number 0-3, defined
/// (libjpeg substitutes the standard table 0 or 1, zune-jpeg not) and `Raw::check`ed),
/// per_scan_setup's JERR_BAD_MCU_SIZE and latch_quant_tables' JERR_NO_QUANT_TABLE at a component's
/// first scan. A frame that repeats a component id is Wine's. A progression inconsistent with the earlier scans (JWRN_BOGUS_PROGRESSION) is only
/// a warning and stays ours. Constant work per scan, no allocation.
fn progressive_sos(sos: &[u8], sof: &[u8], st: &State, latched: &mut u16) -> Walk<()> {
    let [n, rest @ ..] = sos else {
        return Err(Wine);
    };
    let n = usize::from(*n);
    if !(1..=4).contains(&n) || rest.len() != 2 * n + 3 {
        return Err(Wine);
    }
    let [_, _, _, _, _, nf, comps @ ..] = sof else {
        return Err(Wine);
    };
    let (comps, []) = comps.as_chunks::<3>() else {
        return Err(Wine);
    };
    if usize::from(*nf) != comps.len() || comps.len() > 10 {
        return Err(Wine);
    }
    // get_sof renames a repeated id ((largest so far) + 1) and get_sos looks up the new ids, while
    // zune-jpeg takes the first raw match, so the two decode different components;
    // Wine's, as in sof()
    if (1..comps.len()).any(|k| comps[..k].iter().any(|c| c[0] == comps[k][0])) {
        return Err(Wine);
    }
    let (sel, params) = rest.split_at(2 * n);
    let [ss, se, a] = *params else {
        return Err(Wine);
    };
    let (ah, al) = (a >> 4, a & 15);
    let bad = if ss == 0 {
        se != 0
    } else {
        se < ss || se > 63 || n != 1
    };
    if bad || (ah != 0 && al + 1 != ah) || al > 13 {
        return Err(Wine);
    }
    let mut in_scan = 0u16;
    let mut blocks = 0u32;
    for s in sel.as_chunks::<2>().0 {
        let ci = comps.iter().position(|c| c[0] == s[0]).ok_or(Wine)?;
        if in_scan & 1 << ci != 0 {
            return Err(Wine);
        }
        in_scan |= 1 << ci;
        let c = comps[ci];
        blocks += u32::from(c[1] >> 4) * u32::from(c[1] & 15);
        if *latched & 1 << ci == 0 {
            st.quant
                .get(usize::from(c[2]))
                .and_then(Option::as_ref)
                .ok_or(Wine)?;
            *latched |= 1 << ci;
        }
        let table = if ss != 0 {
            Some((s[1] & 15, false))
        } else if ah == 0 {
            Some((s[1] >> 4, true))
        } else {
            None
        };
        if let Some((t, dc)) = table {
            if t > 3 {
                return Err(Wine);
            }
            let slot = usize::from(t) + if dc { 0 } else { 4 };
            st.tables[slot].as_ref().ok_or(Wine)?.check(dc)?;
        }
    }
    if n > 1 && blocks > 10 {
        return Err(Wine);
    }
    Ok(())
}

/// One scan (SOS data `sos`, entropy-coded data from `at`): whether it is the file's only scan
/// (the first, with every component: libjpeg's single-scan mode) and the index of the marker after
/// it.
fn scan(
    b: &[u8],
    at: usize,
    sos: &[u8],
    f: &Frame,
    st: &State,
    seen: &mut [bool; 4],
    first: bool,
) -> Walk<(bool, usize)> {
    let [n, rest @ ..] = sos else {
        return Err(Wine);
    };
    let n = usize::from(*n);
    if !(1..=4).contains(&n) || rest.len() != 2 * n + 3 {
        return Err(Wine);
    }
    let (sel, params) = rest.split_at(2 * n);
    // Ss 0, Se 63, Ah = Al = 0 (else JWRN_NOT_SEQUENTIAL, and IJG 9 sizes blocks from Se)
    if params != [0, 63, 0] {
        return Err(Wine);
    }
    let mut comps = [(0usize, 0usize, 0usize); 4];
    // libjpeg latches a component's quantisation table when its first scan starts
    let mut quant = [[0u16; 64]; 4];
    for (k, s) in sel.as_chunks::<2>().0.iter().enumerate() {
        let ci = f.comps[..f.n]
            .iter()
            .position(|c| c.id == s[0])
            .ok_or(Wine)?;
        if seen[ci] {
            return Err(Wine); // a component in two scans (or twice in one)
        }
        seen[ci] = true;
        let (dc, ac) = (usize::from(s[1] >> 4), usize::from(s[1] & 15));
        if dc > 3 || ac > 3 {
            return Err(Wine);
        }
        comps[k] = (ci, dc, ac + 4);
        quant[k] = st.quant[usize::from(f.comps[ci].tq)].ok_or(Wine)?;
    }
    let mut tables: [Option<Table>; 8] = Default::default();
    for &(_, dc, ac) in &comps[..n] {
        for (slot, is_dc) in [(dc, true), (ac, false)] {
            if tables[slot].is_none() {
                // a table the file never defined: libjpeg substitutes the standard one
                // (jpeg_std_huff_table), zune-jpeg does not
                tables[slot] = Some(st.tables[slot].as_ref().ok_or(Wine)?.table(is_dc)?);
            }
        }
    }
    // jdinput per_scan_setup: one component: its blocks; else MCUs of hmax x vmax blocks
    let (w, h) = (u64::from(f.width), u64::from(f.height));
    let (mcus, blocks) = if n == 1 {
        let c = f.comps[comps[0].0];
        let bw = (w * u64::from(c.h)).div_ceil(8 * u64::from(f.hmax));
        let bh = (h * u64::from(c.v)).div_ceil(8 * u64::from(f.vmax));
        (bw * bh, [1, 0, 0, 0])
    } else {
        let mut bl = [0u8; 4];
        for (k, &(ci, ..)) in comps[..n].iter().enumerate() {
            bl[k] = f.comps[ci].h * f.comps[ci].v;
        }
        if bl.iter().map(|&x| u32::from(x)).sum::<u32>() > 10 {
            return Err(Wine); // JERR_BAD_MCU_SIZE
        }
        let mw = w.div_ceil(8 * u64::from(f.hmax));
        let mh = h.div_ceil(8 * u64::from(f.vmax));
        (mw * mh, bl)
    };
    let mut r = Bits::new(b, at);
    let interval = u64::from(st.restart);
    let mut pred = [0i32; 4];
    let mut rst = 0u8;
    for m in 0..mcus {
        if interval > 0 && m > 0 && m % interval == 0 {
            let p = r.end()?;
            let (code, j) = marker(b, p)?;
            if code != 0xd0 + (rst & 7) {
                return Err(Wine); // JWRN_MUST_RESYNC
            }
            rst = rst.wrapping_add(1);
            r = Bits::new(b, j);
            pred = [0; 4];
        }
        for (k, &(_, dc, ac)) in comps[..n].iter().enumerate() {
            let (Some(dct), Some(act)) = (&tables[dc], &tables[ac]) else {
                return Err(Wine);
            };
            for _ in 0..blocks[k] {
                block(&mut r, dct, act, &quant[k], &mut pred[k])?;
            }
        }
    }
    if first && n == f.n {
        // Wine drives libjpeg without jpeg_finish_decompress, so in single-scan mode nothing after
        // the last MCU is read: data bytes left there change no pixel (walk() still wants the EOI
        // next, so zune-jpeg finds no other scan)
        return Ok((true, r.skip()?));
    }
    Ok((false, r.end()?))
}

/// A coefficient's value from its `s` magnitude bits (F.2.2.1 EXTEND).
fn extend(v: i32, s: u8) -> i32 {
    if s > 0 && v < 1 << (s - 1) {
        v - (1 << s) + 1
    } else {
        v
    }
}

/// One block (F.2.2.1, F.2.2.2): the DC difference and the AC run/size codes up to EOB or the
/// 64th coefficient. A coefficient or zero run past 63 (libjpeg writes it to coefficient 63), a DC
/// value an 8-bit frame cannot have and a dequantised value past `MAX_DEQUANT` are Wine's.
fn block(r: &mut Bits, dc: &Table, ac: &Table, q: &[u16; 64], pred: &mut i32) -> Walk<()> {
    let s = r.decode(dc)?;
    *pred += extend(r.bits(s)?, s);
    if pred.abs() > 2047 || pred.abs() * i32::from(q[0]) > MAX_DEQUANT {
        return Err(Wine);
    }
    let mut k = 1;
    while k < 64 {
        let rs = r.decode(ac)?;
        let (run, size) = (rs >> 4, rs & 15);
        if size == 0 {
            if run != 15 {
                return Ok(());
            }
            k += 16;
            if k > 64 {
                return Err(Wine);
            }
            continue;
        }
        k += usize::from(run);
        if k > 63 {
            return Err(Wine);
        }
        if extend(r.bits(size)?, size).abs() * i32::from(q[k]) > MAX_DEQUANT {
            return Err(Wine);
        }
        k += 1;
    }
    Ok(())
}
