// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The convert fuzz entry point, shared by fuzz_targets/convert.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_wic::codec::{self, Kind};
use vmmate_wic::convert::TARGETS;
use vmmate_wic::fmt::ALL;
use vmmate_wic::rect::{self, Rect};

struct In<'a>(&'a [u8]);

impl In<'_> {
    fn u8(&mut self) -> u8 {
        let Some((&b, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        b
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
    }
    /// mostly small values, sometimes anything (negative, near i32::MAX)
    fn coord(&mut self) -> i32 {
        match self.u8() % 8 {
            0 => self.u32() as i32,
            1 => -i32::from(self.u8()),
            _ => i32::from(self.u8() % 72),
        }
    }
}

/// Destination size and stride: around the rectangle's needs, sometimes off by a little or a lot.
fn dst_layout(i: &mut In, row: u64, h: u64) -> (u32, usize) {
    let stride = match i.u8() % 6 {
        0 => i.u32(),
        1 => row.saturating_sub(1) as u32,
        _ => (row + u64::from(i.u8() % 9)) as u32,
    };
    let need = u64::from(stride) * h.saturating_sub(1) + row;
    let size = match i.u8() % 5 {
        0 => u64::from(i.u16()),
        1 => need.saturating_sub(1),
        _ => need,
    };
    (stride, size.min(8 << 20) as usize)
}

pub fn run(data: &[u8]) {
    let mut i = In(data);
    let mode = i.u8();
    let df = TARGETS[usize::from(i.u8()) % TARGETS.len()];
    let rc = (mode & 2 != 0).then(|| Rect {
        x: i.coord(),
        y: i.coord(),
        w: i.coord(),
        h: i.coord(),
    });
    let pal_n = usize::from(i.u8());
    if mode & 1 == 0 {
        // a decoded frame
        let (stride_sel, size_sel) = (i.u8(), i.u8());
        let body = i.0;
        let kind = Kind::sniff(body)
            .unwrap_or([Kind::Png, Kind::Jpeg, Kind::Bmp][usize::from(mode >> 2) % 3]);
        let Ok(f) = codec::decode_capped(kind, body, codec::FUZZ_CAP) else {
            return;
        };
        let (w, h, sf) = (f.info.width, f.info.height, f.info.fmt);
        let row = |y: usize| f.pixels.get(y * f.stride..)?.get(..f.stride);
        let pal: Vec<u32> = match &f.info.palette {
            Some(p) => p.iter().copied().take(pal_n).collect(),
            None => vmmate_wic::convert::gray_palette(sf).unwrap_or_default(),
        };
        let r = rect::rect_or_full(rc, w, h).unwrap_or(Rect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        });
        let drow = rect::row_bytes(r.w, df.bpp().max(sf.bpp())).unwrap_or(0) as u64;
        let mut j = In(&[stride_sel, size_sel, stride_sel ^ size_sel]);
        let (stride, size) = dst_layout(&mut j, drow, r.h.max(0) as u64);
        let mut dst = vec![0u8; size];
        let _ = rect::convert_rect(sf, row, w, h, df, rc, stride, &mut dst, &pal);
        let _ = rect::copy_rect(sf.bpp(), row, w, h, rc, stride, &mut dst);
        return;
    }
    // synthetic rows of any source format
    let sf = ALL[usize::from(i.u8()) % ALL.len()];
    let w = u32::from(i.u16() % 2049);
    let h = u32::from(i.u8() % 65);
    let src_stride = rect::row_bytes(w as i32, sf.bpp()).unwrap_or(0) + usize::from(i.u8() % 4);
    let r = rect::rect_or_full(rc, w, h).unwrap_or(Rect {
        x: 0,
        y: 0,
        w: 1,
        h: 1,
    });
    let drow = rect::row_bytes(r.w, df.bpp().max(sf.bpp())).unwrap_or(0) as u64;
    let (stride, size) = dst_layout(&mut i, drow, r.h.max(0) as u64);
    let pal: Vec<u32> = (0..pal_n).map(|_| i.u32()).collect();
    let src = i.0;
    // rows past the input's end are short or missing (a source shorter than it says)
    let row = |y: usize| {
        let s = src.get(y * src_stride..)?;
        Some(&s[..s.len().min(src_stride)])
    };
    let mut dst = vec![0u8; size];
    let _ = rect::convert_rect(sf, row, w, h, df, rc, stride, &mut dst, &pal);
    let _ = rect::copy_rect(sf.bpp(), row, w, h, rc, stride, &mut dst);
}
