//! `dxbcdump <file.dxbc>`: the signatures and one line per instruction (opcode name,
//! operand register types and indices): a rough disassembly for shaders the translator
//! does not handle yet (geometry, hull, domain).
fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("usage: dxbcdump <file.dxbc>");
    let bytes = std::fs::read(&path).expect("read");
    let c = vmmate_dxbc::Container::parse(&bytes).expect("container");
    if let Ok(sig) = c.input_signature() {
        for e in sig {
            println!("in  {e:?}");
        }
    }
    if let Ok(sig) = c.output_signature() {
        for e in sig {
            println!("out {e:?}");
        }
    }
    let prog = c.program().expect("program");
    println!("{:?}", vmmate_dxbc::program_header(prog));
    for ins in vmmate_dxbc::program::decode(prog).expect("decode") {
        let ops: Vec<String> = ins
            .operands
            .iter()
            .map(|o| {
                let idx: Vec<String> = o.indices.iter().map(|i| i.imm.to_string()).collect();
                if o.imm.is_empty() {
                    format!("t{:#x}[{}]", o.ty, idx.join(","))
                } else {
                    format!("imm{:?}", o.imm)
                }
            })
            .collect();
        println!("{:24} {} {:?}", ins.op.name, ops.join(" "), ins.raw);
    }
}
