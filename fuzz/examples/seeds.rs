//! Writes seed corpora for the fuzz targets: `seeds <out dir> [extra .dxbc/.cso dirs...]`.
//!
//! - DXBC: the translator's hand-assembled catalog and per-opcode probes
//!   (crates/vmmate-dxbc/tests/shaders), the DXBC containers the D3D9 translator writes
//!   for the d3d9 seeds, and every `.dxbc` in the extra directories (e.g. the gitignored
//!   real-shader corpus tests/dxbc/obs of a main checkout).
//! - DXIL: every `.cso` under crates/vmmate-dxil/tests and tests/d3d12, and the extra dirs.
//! - Root signatures: the RTS0 parts of those containers, bare and in their container.
//! - D3D9: `.d3d9` token files (little-endian u32) in the extra directories; each is
//!   written with the 16-byte variant prefix the d3d9_sm target expects.
//! - MPEG-2 / VP8 video (vmmate-media): the decoders' test clips (an elementary stream, and the
//!   IVF clip's frames each prefixed by its 16-bit little-endian length for vp8dec).

#[path = "../../crates/vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use std::path::{Path, PathBuf};

fn files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            files(&p, ext, out);
        } else if p.extension().is_some_and(|e| e == ext) {
            out.push(p);
        }
    }
}

fn write(dir: &Path, name: &str, n: usize, bytes: &[u8]) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{name}-{n:05}")), bytes).unwrap();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out = PathBuf::from(
        args.first()
            .expect("usage: seeds <out dir> [extra dirs...]"),
    );
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let extra: Vec<PathBuf> = args[1..].iter().map(PathBuf::from).collect();

    let mut dxbc: Vec<Vec<u8>> = shaders::all().into_iter().map(|(_, b)| b).collect();
    for op in vmmate_dxbc::opcodes::OPCODES.iter() {
        if let shaders::probe::Probe::Shader(b) = shaders::probe::probe(op) {
            dxbc.push(b);
        }
    }
    let mut d3d9: Vec<Vec<u8>> = Vec::new();
    let mut cso = Vec::new();
    files(&root.join("crates/vmmate-dxil/tests"), "cso", &mut cso);
    files(&root.join("tests/d3d12"), "cso", &mut cso);
    for d in &extra {
        let mut v = Vec::new();
        files(d, "dxbc", &mut v);
        dxbc.extend(v.iter().map(|p| std::fs::read(p).unwrap()));
        files(d, "cso", &mut cso);
        let mut t = Vec::new();
        files(d, "d3d9", &mut t);
        d3d9.extend(t.iter().map(|p| std::fs::read(p).unwrap()));
    }
    let dxil: Vec<Vec<u8>> = cso.iter().map(|p| std::fs::read(p).unwrap()).collect();

    // D3D9 seeds and their translations (more DXBC seeds)
    for (n, t) in d3d9.iter().enumerate() {
        let mut b = vec![0u8; 16];
        b.extend_from_slice(t);
        write(&out.join("d3d9_sm"), "seed", n, &b);
        let toks = vmmate_shader_fuzz::tokens(t);
        if let Ok(p) = vmmate_d3d9::sm::parse(&toks) {
            let (vv, pv) = vmmate_shader_fuzz::d3d9_variants(&[]);
            let r = if p.is_vertex() {
                vmmate_d3d9::sm::translate_vs(&p, &vv)
            } else {
                vmmate_d3d9::sm::translate_ps(&p, &pv)
            };
            if let Ok((b, _)) = r {
                dxbc.push(b);
            }
        }
    }

    for (n, b) in dxbc.iter().enumerate() {
        write(&out.join("dxbc_container"), "seed", n, b);
        write(&out.join("dxbc_msl"), "seed", n, b);
        if let Ok(c) = vmmate_dxbc::Container::parse(b)
            && let Some(p) = c.program()
        {
            write(&out.join("dxbc_decode"), "seed", n, p);
        }
    }
    let mut rs = 0;
    for (n, b) in dxil.iter().enumerate() {
        write(&out.join("dxil_parse"), "seed", n, b);
        write(&out.join("dxil_msl"), "seed", n, b);
        if let Ok(c) = vmmate_dxil::container::Container::parse(b)
            && let Some(r) = c.root_signature()
        {
            write(&out.join("rootsig"), "seed", rs, r);
            write(&out.join("rootsig"), "container", rs, b);
            rs += 1;
        }
    }
    let media = root.join("crates/vmmate-media/tests/data");
    write(
        &out.join("mpeg2dec"),
        "seed",
        0,
        &std::fs::read(media.join("tiny-mpeg2.m2v")).unwrap(),
    );
    let ivf = std::fs::read(media.join("tiny-vp8.ivf")).unwrap();
    let mut vp8 = Vec::new();
    let mut at = u16::from_le_bytes([ivf[6], ivf[7]]) as usize;
    while at + 12 <= ivf.len() {
        let n = u32::from_le_bytes(ivf[at..at + 4].try_into().unwrap()) as usize;
        at += 12;
        let Some(f) = ivf.get(at..at + n) else { break };
        vp8.extend_from_slice(&(f.len().min(0xffff) as u16).to_le_bytes());
        vp8.extend_from_slice(&f[..f.len().min(0xffff)]);
        at += n;
    }
    write(&out.join("vp8dec"), "seed", 0, &vp8);
    eprintln!(
        "seeds: {} dxbc, {} dxil, {rs} root signatures, {} d3d9",
        dxbc.len(),
        dxil.len(),
        d3d9.len()
    );
}
