//! Shared by the ff_* tests (included with #[path]): a small DXBC evaluator for the generated
//! fixed-function shaders (the ALU and integer operations they use, relative constant-buffer
//! reads, and `sample` from 1 x 1 textures).
#![allow(
    dead_code,
    reason = "included by #[path] in several test binaries; each uses only part of it"
)]

use std::collections::HashMap;
use vmmate_dxbc::opcodes::reg;
use vmmate_dxbc::program::{Operand, Select};

/// Runs a shader's program on one vertex or pixel: `inputs` by v#, `cbs` by slot. Returns
/// the outputs and the temps after the last instruction.
pub fn run(
    dxbc: &[u8],
    inputs: &HashMap<u32, [f32; 4]>,
    cbs: &HashMap<u32, Vec<[f32; 4]>>,
) -> (HashMap<u64, [f32; 4]>, HashMap<u64, [f32; 4]>) {
    run_with(dxbc, inputs, cbs, &HashMap::new())
}

/// [`run`] with 1 x 1 textures by t#: `sample` reads the texture's colour.
pub fn run_with(
    dxbc: &[u8],
    inputs: &HashMap<u32, [f32; 4]>,
    cbs: &HashMap<u32, Vec<[f32; 4]>>,
    textures: &HashMap<u64, [f32; 4]>,
) -> (HashMap<u64, [f32; 4]>, HashMap<u64, [f32; 4]>) {
    let c = vmmate_dxbc::Container::parse(dxbc).unwrap();
    let prog = vmmate_dxbc::program::decode(c.program().unwrap()).unwrap();
    let mut temps: HashMap<u64, [u32; 4]> = HashMap::new();
    let mut outs: HashMap<u64, [u32; 4]> = HashMap::new();
    let read = |o: &Operand, temps: &HashMap<u64, [u32; 4]>| -> [u32; 4] {
        let v: [u32; 4] = match o.ty {
            reg::IMMEDIATE32 if o.imm.len() == 4 => [o.imm[0], o.imm[1], o.imm[2], o.imm[3]],
            reg::IMMEDIATE32 => [o.imm[0]; 4],
            reg::TEMP => temps.get(&o.indices[0].imm).copied().unwrap_or([0; 4]),
            reg::INPUT => inputs
                .get(&(o.indices[0].imm as u32))
                .copied()
                .unwrap_or_else(|| panic!("input v{} not fed", o.indices[0].imm))
                .map(f32::to_bits),
            reg::CONSTANT_BUFFER => {
                let rel = o.indices[1].rel.as_ref().map_or(0, |x| {
                    let t = temps.get(&x.indices[0].imm).copied().unwrap_or([0; 4]);
                    let Select::Select1(k) = x.select else {
                        panic!("relative index select {:?}", x.select);
                    };
                    t[usize::from(k)] as usize
                });
                let (slot, r) = (o.indices[0].imm as u32, o.indices[1].imm as usize + rel);
                let b = &cbs[&slot];
                assert!(r < b.len(), "cb{slot}[{r}] past {}", b.len());
                b[r].map(f32::to_bits)
            }
            t => panic!("operand type {t:#x}"),
        };
        let mut v = match o.select {
            Select::Swizzle(s) => s.map(|k| v[usize::from(k)]),
            Select::Select1(k) => [v[usize::from(k)]; 4],
            _ => v,
        };
        if o.modifier & 2 != 0 {
            v = v.map(|x| x & 0x7fff_ffff);
        }
        if o.modifier & 1 != 0 {
            v = v.map(|x| x ^ 0x8000_0000);
        }
        v
    };
    // if / else / endif: (the enclosing block runs, this block runs)
    let mut blocks: Vec<(bool, bool)> = Vec::new();
    for i in prog.iter().filter(|i| !i.op.name.starts_with("dcl")) {
        let runs = blocks.last().is_none_or(|b| b.1);
        match i.op.name {
            "if" => {
                // test nonzero: control bit 0x80
                let nonzero = read(&i.operands[0], &temps)[0] != 0;
                blocks.push((runs, runs && nonzero == (i.controls & 0x80 != 0)));
                continue;
            }
            "else" => {
                let (outer, taken) = blocks.pop().expect("else without if");
                blocks.push((outer, outer && !taken));
                continue;
            }
            "endif" => {
                blocks.pop().expect("endif without if");
                continue;
            }
            _ if !runs => continue,
            _ => {}
        }
        if i.op.name == "ret" {
            break;
        }
        if i.op.name == "sincos" {
            // two destinations, the sine then the cosine, each of the source lanes its mask names
            let x = read(&i.operands[2], &temps).map(f32::from_bits);
            for (d, sine) in [(&i.operands[0], true), (&i.operands[1], false)] {
                let Select::Mask(mask) = d.select else {
                    panic!("destination select {:?}", d.select);
                };
                assert_eq!(d.ty, reg::TEMP, "sincos destination");
                let e = temps.entry(d.indices[0].imm).or_insert([0; 4]);
                for k in 0..4 {
                    if mask & (1 << k) != 0 {
                        e[k] = if sine { x[k].sin() } else { x[k].cos() }.to_bits();
                    }
                }
            }
            continue;
        }
        let s: Vec<[f32; 4]> = if i.op.name == "sample" {
            let t = i.operands[2].indices[0].imm;
            vec![*textures.get(&t).unwrap_or_else(|| panic!("t{t} not bound"))]
        } else {
            i.operands[1..]
                .iter()
                .map(|o| read(o, &temps).map(f32::from_bits))
                .collect()
        };
        let b = |x: bool| if x { f32::from_bits(u32::MAX) } else { 0.0 };
        let dot = |n: usize| (0..n).map(|k| s[0][k] * s[1][k]).sum::<f32>();
        let r: [f32; 4] = match i.op.name {
            "mov" | "sample" => s[0],
            "add" => std::array::from_fn(|k| s[0][k] + s[1][k]),
            "mul" => std::array::from_fn(|k| s[0][k] * s[1][k]),
            "mad" => std::array::from_fn(|k| s[0][k] * s[1][k] + s[2][k]),
            "div" => std::array::from_fn(|k| s[0][k] / s[1][k]),
            "max" => std::array::from_fn(|k| s[0][k].max(s[1][k])),
            "min" => std::array::from_fn(|k| s[0][k].min(s[1][k])),
            "dp2" => [dot(2); 4],
            "dp3" => [dot(3); 4],
            "dp4" => [dot(4); 4],
            "rsq" => s[0].map(|x| 1.0 / x.sqrt()),
            "sqrt" => s[0].map(f32::sqrt),
            "exp" => s[0].map(f32::exp2),
            "log" => s[0].map(f32::log2),
            "eq" => std::array::from_fn(|k| b(s[0][k] == s[1][k])),
            "ne" => std::array::from_fn(|k| b(s[0][k] != s[1][k])),
            "lt" => std::array::from_fn(|k| b(s[0][k] < s[1][k])),
            "ge" => std::array::from_fn(|k| b(s[0][k] >= s[1][k])),
            "movc" => std::array::from_fn(|k| {
                if s[0][k].to_bits() != 0 {
                    s[1][k]
                } else {
                    s[2][k]
                }
            }),
            "and" => std::array::from_fn(|k| f32::from_bits(s[0][k].to_bits() & s[1][k].to_bits())),
            "ftou" => s[0].map(|x| f32::from_bits(x as u32)),
            "umin" => {
                std::array::from_fn(|k| f32::from_bits(s[0][k].to_bits().min(s[1][k].to_bits())))
            }
            "ishl" => std::array::from_fn(|k| {
                f32::from_bits(s[0][k].to_bits() << (s[1][k].to_bits() & 31))
            }),
            op => panic!("op {op} not evaluated"),
        };
        let r = if i.saturate {
            r.map(|x| x.clamp(0.0, 1.0))
        } else {
            r
        };
        let d = &i.operands[0];
        let Select::Mask(mask) = d.select else {
            panic!("destination select {:?}", d.select);
        };
        let map = match d.ty {
            reg::TEMP => &mut temps,
            reg::OUTPUT => &mut outs,
            t => panic!("destination type {t:#x}"),
        };
        let e = map.entry(d.indices[0].imm).or_insert([0; 4]);
        for k in 0..4 {
            if mask & (1 << k) != 0 {
                e[k] = r[k].to_bits();
            }
        }
    }
    let f = |m: HashMap<u64, [u32; 4]>| {
        m.into_iter()
            .map(|(k, v)| (k, v.map(f32::from_bits)))
            .collect()
    };
    (f(outs), f(temps))
}
