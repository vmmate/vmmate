//! Translate DXIL containers to MSL:
//! `cargo run -p vmmate-dxil --example dxil2msl -- [--root|--slotmap] file.cso [out.metal]`
//! (`--slotmap`: the D3D12 replay's slot model, each declared range at the next slots of its
//! class as vmmate-d3d12 `stage_binds` places them, typed UAVs numbered apart from 16)
fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // --root: the root-signature binding model (embedded RTS0, else one table per class)
    let root = args.iter().any(|a| a == "--root");
    let slotmap = args.iter().any(|a| a == "--slotmap");
    // --srv-buffers: raw / structured SRVs as buffers (vmmate-gpu's slot models)
    let srv_buffers = args.iter().any(|a| a == "--srv-buffers");
    args.retain(|a| a != "--root" && a != "--slotmap" && a != "--srv-buffers");
    let Some(path) = args.first() else {
        eprintln!("usage: dxil2msl <file.cso> [out.metal]");
        std::process::exit(2);
    };
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{path}: {e}");
            std::process::exit(1);
        }
    };
    let mut opts = vmmate_dxil::Options {
        srv_buffers,
        ..Default::default()
    };
    if root {
        let layout = vmmate_dxil::container::Container::parse(&bytes)
            .ok()
            .and_then(|c| c.root_signature().map(vmmate_dxil::rootsig::parse_rts0))
            .unwrap_or_else(|| {
                vmmate_dxil::parse(&bytes).map(|s| vmmate_dxil::rootsig::synthesize(&s.info))
            });
        match layout {
            Ok(l) => opts.binding = vmmate_dxil::msl::Binding::Root(l),
            Err(e) => {
                eprintln!("{path}: {e}");
                std::process::exit(1);
            }
        }
    }
    if slotmap {
        use vmmate_dxil::meta::{ResClass, ResKind};
        let s = match vmmate_dxil::parse(&bytes) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{path}: {e}");
                std::process::exit(1);
            }
        };
        let mut map = Vec::new();
        for class in [
            ResClass::Srv,
            ResClass::Uav,
            ResClass::Cbv,
            ResClass::Sampler,
        ] {
            let (mut next, mut typed) = (0u32, 16u32);
            let mut list = s.info.resources.list(class).to_vec();
            list.sort_by_key(|r| (r.space, r.lower));
            for r in list {
                let count = if r.size == u32::MAX { 8 } else { r.size };
                let apart = class == ResClass::Uav
                    && !matches!(r.kind, ResKind::RawBuffer | ResKind::StructuredBuffer);
                let n = if apart { &mut typed } else { &mut next };
                map.push(vmmate_dxil::msl::SlotRange {
                    class,
                    space: r.space,
                    lower: r.lower,
                    count,
                    slot: *n,
                });
                *n += count;
            }
        }
        opts.binding = vmmate_dxil::msl::Binding::SlotMap(map);
    }
    match vmmate_dxil::translate(&bytes, &opts) {
        Ok(t) => match args.get(1) {
            Some(out) => {
                if let Err(e) = std::fs::write(out, &t.source) {
                    eprintln!("{out}: {e}");
                    std::process::exit(1);
                }
            }
            None => print!("{}", t.source),
        },
        Err(e) => {
            eprintln!("{path}: {e}");
            std::process::exit(1);
        }
    }
}
