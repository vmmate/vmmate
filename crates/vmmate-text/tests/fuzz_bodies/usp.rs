// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// The usp fuzz entry point, shared by fuzz_targets/usp.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver), so both fuzz the same code.
//
// The Uniscribe entry layer with the sizes an app passes, under the contract the gdi32 face
// (vmmate-gdi32 imp.rs) checks before calling in: ScriptItemize(OpenType) with any cMaxItems and
// a buffer of that many items, ScriptIsComplex, ScriptBreak per item, ScriptLayout over the item
// levels and over raw levels, then ScriptCPtoX, ScriptXtoCP and ScriptGetLogicalWidths over
// app-made cluster, visual-attribute and advance arrays (clusters below cGlyphs, the face's
// precondition; advances any i32).
//
// Input: max_items byte, flags byte, script byte, glyph-count byte, u16 LE text length (at most
// 512 units), the text as u16 LE, then the bytes the caret arrays are made from.
use vmmate_text::brk;
use vmmate_text::itemize::{self, Nls};
use vmmate_text::types::{
    SCRIPT_ANALYSIS, SCRIPT_CONTROL, SCRIPT_ITEM, SCRIPT_LOGATTR, SCRIPT_STATE, SCRIPT_VISATTR,
};
use vmmate_text::{bidi, usp};

/// GetStringTypeW by rule: C1 from ASCII classes, C2 from the crate's BiDi table.
struct FuzzNls;

impl Nls for FuzzNls {
    fn ctype1(&self, s: &[u16], out: &mut [u16]) {
        for (o, &c) in out.iter_mut().zip(s) {
            *o = 0x200
                | match c {
                    0x30..=0x39 => 0x84,
                    0x41..=0x5a => 0x101,
                    0x61..=0x7a => 0x102,
                    0x20 => 0x48,
                    0x00..=0x1f | 0x7f | 0x200b..=0x200f | 0x202a..=0x202e | 0x2066..=0x2069 => {
                        0x20
                    }
                    0x21..=0x7e => 0x10,
                    _ => 0x100,
                };
        }
    }
    fn ctype2(&self, s: &[u16], out: &mut [u16]) {
        for (o, &c) in out.iter_mut().zip(s) {
            *o = match bidi::direction(c) {
                bidi::L => 1,
                bidi::R | bidi::AL => 2,
                bidi::EN => 3,
                bidi::ES => 4,
                bidi::ET => 5,
                bidi::AN => 6,
                bidi::CS => 7,
                bidi::B => 8,
                bidi::S => 9,
                bidi::WS => 10,
                bidi::ON => 11,
                _ => 0,
            };
        }
    }
    fn convert_default_locale(&self, lcid: u32) -> u32 {
        if lcid == 0x0400 { 0x0409 } else { lcid }
    }
    fn is_valid_locale(&self, lcid: u32) -> bool {
        matches!(lcid, 0x0409 | 0x0401 | 0x0429 | 0x041e | 0x0439)
    }
    fn digit_substitution(&self, lcid: u32) -> Option<u32> {
        match lcid {
            0x0401 => Some(0),
            0x0429 => Some(2),
            0x041e => Some(3),
            0x0439 => None,
            _ => Some(1),
        }
    }
}

pub fn run(data: &[u8]) {
    if data.len() < 6 {
        return;
    }
    let (max_items, flags, escript, glyph_byte) = (i32::from(data[0]), data[1], data[2], data[3]);
    let n_text = usize::from(u16::from_le_bytes([data[4], data[5]])).min(512);
    let rest = &data[6..];
    let text: Vec<u16> = rest
        .as_chunks::<2>()
        .0
        .iter()
        .take(n_text)
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    let mut tail = &rest[(text.len() * 2).min(rest.len())..];
    let mut byte = || {
        let Some((&b, t)) = tail.split_first() else {
            return 0;
        };
        tail = t;
        b
    };

    let nls = FuzzNls;
    let control = SCRIPT_CONTROL(u32::from(flags & 0xf0) << 12 | 0x0409);
    let mut state = SCRIPT_STATE(0);
    state.set_uBidiLevel(u16::from(flags >> 4) & 3);
    state.set_fOverrideDirection(u16::from(flags >> 6) & 1);
    let mut items = vec![SCRIPT_ITEM::default(); usize::try_from(max_items).unwrap_or(0)];
    let mut tags = vec![0u32; items.len()];
    let mut n_items = 0;
    let _ = itemize::is_complex(&nls, &text, u32::from(flags & 3));
    if !text.is_empty() {
        let hr = itemize::itemize(
            &nls,
            &text,
            max_items,
            (flags & 1 != 0).then_some(&control),
            (flags & 2 != 0).then_some(&state),
            &mut items,
            (flags & 4 != 0).then_some(&mut tags[..]),
            &mut n_items,
        );
        if hr == 0 {
            let ni = usize::try_from(n_items)
                .unwrap_or(0)
                .min(items.len().saturating_sub(1));
            let mut la = vec![SCRIPT_LOGATTR(0); text.len()];
            let mut levels = Vec::with_capacity(ni);
            for i in 0..ni {
                let (st, en) = (items[i].iCharPos, items[i + 1].iCharPos);
                let (Ok(st), Ok(en)) = (usize::try_from(st), usize::try_from(en)) else {
                    continue;
                };
                if st < en && en <= text.len() {
                    let _ = brk::script_break(&text[st..en], &items[i].a, &mut la[st..en]);
                }
                levels.push(items[i].a.s.uBidiLevel() as u8);
            }
            let (mut v2l, mut l2v) = (vec![0i32; levels.len()], vec![0i32; levels.len()]);
            let _ = itemize::layout(&levels, Some(&mut v2l), Some(&mut l2v));
        }
    }
    let raw_levels: Vec<u8> = (0..usize::from(byte() & 63))
        .map(|_| byte() & 0x3f)
        .collect();
    let mut v2l = vec![0i32; raw_levels.len()];
    let mut l2v = vec![0i32; raw_levels.len()];
    let _ = itemize::layout(
        &raw_levels,
        Some(&mut v2l),
        (flags & 8 != 0).then_some(&mut l2v[..]),
    );

    // the caret functions: the face hands n_chars clusters and n_glyphs visual attributes and
    // advances, with every cluster below n_glyphs
    let n_chars = text.len().clamp(1, 256);
    let n_glyphs = usize::from(glyph_byte).max(1);
    let lc: Vec<u16> = (0..n_chars)
        .map(|_| u16::from(byte()) % n_glyphs as u16)
        .collect();
    let sva: Vec<SCRIPT_VISATTR> = (0..n_glyphs)
        .map(|_| SCRIPT_VISATTR(u16::from(byte())))
        .collect();
    let adv: Vec<i32> = (0..n_glyphs)
        .map(|_| {
            let (a, b) = (byte(), byte());
            if a & 0x80 != 0 {
                i32::from_le_bytes([b, byte(), byte(), byte()])
            } else {
                i32::from(b) * 8
            }
        })
        .collect();
    let mut sa = SCRIPT_ANALYSIS::default();
    sa.set_eScript(u16::from(escript));
    sa.set_fRTL(u16::from(flags >> 5) & 1);
    sa.set_fLogicalOrder(u16::from(flags >> 7) & 1);
    let (nc, ng) = (n_chars as i32, n_glyphs as i32);
    for icp in [-2, -1, 0, 1, nc / 2, nc - 1, nc, nc + 1, i32::MAX, i32::MIN] {
        for trailing in [false, true] {
            let _ = usp::cp_to_x(icp, trailing, nc, ng, &lc, &sva, &adv, &sa);
        }
    }
    let total = adv.iter().fold(0i32, |s, &a| s.wrapping_add(a));
    for x in [
        -1,
        0,
        1,
        total / 2,
        total,
        total.wrapping_add(1),
        i32::MAX,
        i32::MIN,
    ] {
        let _ = usp::x_to_cp(x, nc, ng, &lc, &sva, &adv, &sa);
    }
    let mut widths = vec![0i32; n_chars];
    usp::get_logical_widths(&sa, ng, &adv, &lc, &sva, &mut widths);
}
