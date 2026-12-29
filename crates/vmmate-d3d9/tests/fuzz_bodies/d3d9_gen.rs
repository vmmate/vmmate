// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
// The d3d9_gen fuzz entry point, shared by fuzz_targets/d3d9_gen.rs (libFuzzer) and
// tests/fuzz32.rs (the wine-hosted i686 driver). Structured D3D9 shaders: a valid version token
// and instructions whose opcode, length and parameter tokens are well formed in layout but random
// in content (register types, numbers, masks, swizzles, modifiers, relative addressing,
// predication), so most inputs get past the token-level checks into the parser's and
// translator's semantic paths. Needs d3d9_run in scope.

const VERSIONS: [u32; 12] = [
    0xfffe_0101,
    0xfffe_0200,
    0xfffe_0201,
    0xfffe_0300,
    0xffff_0101,
    0xffff_0102,
    0xffff_0103,
    0xffff_0104,
    0xffff_0200,
    0xffff_0201,
    0xffff_0300,
    0xfffe_0100,
];

struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    fn u8(&mut self) -> u8 {
        let Some((&b, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        b
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
    }
}

fn param(b: &mut Bytes<'_>, dst: bool) -> u32 {
    let ty = u32::from(b.u8() % 20);
    let num = u32::from(b.u8()) | if b.u8() & 0xc0 == 0xc0 { 0x700 } else { 0 };
    let flags = b.u8();
    let mut t = 0x8000_0000 | (num & 0x7ff) | (ty & 7) << 28 | (ty & 0x18) << 8;
    if flags & 1 != 0 {
        t |= 1 << 13; // relative addressing
    }
    if dst {
        t |= u32::from(b.u8() & 0xf) << 16; // write mask
        t |= u32::from(flags >> 4 & 7) << 20; // result modifier (sat, pp, centroid)
        t |= u32::from(b.u8() & 0xf) << 24; // shift
    } else {
        t |= u32::from(b.u8()) << 16; // swizzle
        t |= u32::from((flags >> 4) % 14) << 24; // source modifier
    }
    t
}

pub fn run(data: &[u8]) {
    let mut b = Bytes(data);
    let e: Vec<u8> = (0..16).map(|_| b.u8()).collect();
    let version = VERSIONS[usize::from(b.u8()) % VERSIONS.len()];
    let sm2 = version & 0xff00 >= 0x0200;
    let mut t = vec![version];
    while !b.0.is_empty() && t.len() < 4096 {
        let k = b.u8();
        if k == 0xff {
            // a comment block
            let n = u32::from(b.u8() % 8);
            t.push(0xfffe | n << 16);
            t.extend((0..n).map(|_| b.u32()));
            continue;
        }
        if k == 0xfe {
            // a raw token
            t.push(b.u32());
            continue;
        }
        let op = match b.u8() {
            // def / defi / defb (constants follow the destination)
            250..=255 => [81, 47, 48][usize::from(k % 3)],
            0xf0 => 0xfffd, // ps_1_4 phase
            x => u32::from(x % 100),
        };
        let controls = u32::from(b.u8()) << 16 & 0x00ff_0000;
        let flags = b.u8();
        let nparams = usize::from(flags % 6);
        let mut params = Vec::with_capacity(nparams + 2);
        for i in 0..nparams {
            params.push(param(&mut b, i == 0));
            if params.last().is_some_and(|p| p & 1 << 13 != 0) && sm2 && flags & 0x40 != 0 {
                params.push(param(&mut b, false)); // the relative address register
            }
        }
        if matches!(op, 81 | 47) {
            params.truncate(1);
            params.extend((0..4).map(|_| b.u32()));
        }
        let pred = flags & 0x80 != 0 && sm2;
        if pred {
            params.push(param(&mut b, false));
        }
        let mut ins = op | controls | if pred { 1 << 28 } else { 0 };
        if flags & 0x20 != 0 {
            ins |= 1 << 30; // co-issue
        }
        if sm2 {
            ins |= ((params.len() as u32) & 0xf) << 24;
        }
        t.push(ins);
        t.extend(params);
    }
    t.push(0x0000_ffff);
    d3d9_run(&t, &e);
}
