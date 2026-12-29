//! The builder and writers on random, often ill-typed call sequences: no panic, ever; a module
//! with recorded errors is refused by every writer; a module without errors encodes.

mod common;

use common::Rng;
use vmmate_air::air::{self, Access, AddrSpace, AirTarget, KernelArg, KernelSig};
use vmmate_air::bitcode::{self, BitcodeOptions};
use vmmate_air::ir::*;

#[test]
fn random_builder_sequences_never_panic() {
    let mut ok = 0;
    let mut refused = 0;
    for seed in 0..1500u64 {
        let mut r = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1);
        let mut m = air::new_module(&AirTarget::default(), "misuse.metal");
        let i32t = m.i32();
        let f = m.float();
        let v4 = m.vector(4, f);
        let p = m.ptr(i32t, 1);
        let void = m.void();
        let fty = m.function_type(void, vec![p, i32t, f, v4], false);
        let k = m.define("k", fty, Linkage::External, AttrList::default());
        let consts = [
            m.const_i32(1),
            m.const_f32(2.0),
            m.const_i64(3),
            m.const_bool(true),
        ];
        let mut b = m.builder(k);
        let blocks: Vec<BlockId> = (0..1 + r.below(3))
            .map(|i| b.add_block(&format!("b{i}")))
            .collect();
        b.position_at_end(blocks[0]);
        let mut vals: Vec<Value> = vec![
            Value::Arg(0),
            Value::Arg(1),
            Value::Arg(2),
            Value::Arg(3),
            Value::Arg(9),
        ];
        vals.extend(consts);
        let pick = |r: &mut Rng, vals: &[Value]| vals[r.below(vals.len() as u64) as usize];
        for _ in 0..r.below(30) {
            let (a, c) = (pick(&mut r, &vals), pick(&mut r, &vals));
            let v = match r.below(14) {
                0 => b.add(a, c),
                1 => b.fbin(BinOp::FMul, a, c, FastMath::FAST),
                2 => b.load(a, 4, false),
                3 => {
                    b.store(a, c, 4, false);
                    continue;
                }
                4 => b.gep(true, a, &[c]),
                5 => b.icmp(IntPred::Eq, a, c),
                6 => b.select(a, c, a),
                7 => b.extract_element(a, c),
                8 => b.cast(CastOp::BitCast, a, i32t),
                9 => b.shuffle(a, c, &[0, 1]),
                10 => b.extract_value(a, &[0]),
                11 => {
                    let ph = b.phi(i32t);
                    b.add_incoming(ph, a, blocks[0]);
                    ph
                }
                12 => {
                    let t = blocks[r.below(blocks.len() as u64) as usize];
                    b.position_at_end(t);
                    continue;
                }
                _ => b.alloca(v4, 3),
            };
            vals.push(v);
        }
        for &bl in &blocks {
            b.position_at_end(bl);
            if r.below(8) != 0 {
                b.ret(None);
            }
        }
        let has_errors = m.verify().is_err();
        let bc = bitcode::write(&m, &BitcodeOptions::default());
        let text = vmmate_air::text::print(&m);
        assert!(!text.is_empty());
        assert_eq!(
            bc.is_err(),
            has_errors,
            "seed {seed}: the writer must refuse exactly the modules with errors"
        );
        let lib = air::metallib(&[&m], &AirTarget::default(), &BitcodeOptions::default());
        assert!(
            lib.is_err(),
            "seed {seed}: no air.kernel entry, so no library"
        );
        if has_errors { refused += 1 } else { ok += 1 }
    }
    assert!(
        ok > 0 && refused > 0,
        "both outcomes exercised: ok {ok}, refused {refused}"
    );
}

#[test]
fn review_findings_are_refused_not_panics() {
    let target = AirTarget::default();
    // md_value naming a function that does not exist: an error, and air::metallib refuses it
    let mut m = air::new_module(&target, "r.metal");
    let bad = m.md_value(Value::Func(FuncId(999)));
    let node = m.md_node(vec![Some(bad)]);
    m.add_named_md("air.kernel", node);
    assert!(m.verify().is_err());
    assert!(air::metallib(&[&m], &target, &BitcodeOptions::default()).is_err());

    // size_align overflow: None, not a panic or a wrapped size
    let mut m = air::new_module(&target, "r.metal");
    let i64t = m.i64();
    let huge = m.array(1 << 60, i64t);
    let s = m.struct_type(vec![huge, huge], false);
    assert_eq!(air::size_align(&m, s), None);

    // a huge vector constant: an element-count error, no 16 GB allocation
    let f = m.float();
    let v = m.vector(u32::MAX, f);
    let one = m.const_f32(1.0);
    let _ = m.const_aggregate(v, &[one]);
    assert!(m.verify().is_err());

    // a foreign constant id in an aggregate: an error, not an index panic
    let mut m = air::new_module(&target, "r.metal");
    let i32t = m.i32();
    let v2 = m.vector(2, i32t);
    let _ = m.const_aggregate(
        v2,
        &[Value::Const(ConstId(9999)), Value::Const(ConstId(9998))],
    );
    assert!(m.verify().is_err());
}

#[test]
fn i1_vector_constant_uses_aggregate_record() {
    // LLVM's reader accepts CST_CODE_DATA only for i8..i64, half, float and double elements
    let target = AirTarget::default();
    let mut m = Module::new("r.metal", &target.triple, air::DATALAYOUT);
    let i1 = m.int(1);
    let v4 = m.vector(4, i1);
    let (t, f) = (m.const_bool(true), m.const_bool(false));
    let c = m.const_aggregate(v4, &[t, f, t, f]);
    let Value::Const(c) = c else {
        panic!("not a constant")
    };
    m.add_global(Global {
        name: "g".into(),
        ty: v4,
        addrspace: 2,
        constant: true,
        init: Some(c),
        linkage: Linkage::Internal,
        align: Some(1),
        unnamed_addr: false,
    });
    assert!(m.verify().is_ok(), "{:?}", m.errors);
    let bc = bitcode::write(
        &m,
        &BitcodeOptions {
            darwin_wrapper: false,
            ..Default::default()
        },
    )
    .unwrap();
    let blocks = vmmate_dxil::bitstream::parse(&bc).unwrap();
    let consts: Vec<u32> = blocks[1]
        .blocks()
        .filter(|b| b.id == 11)
        .flat_map(|b| b.records().map(|r| r.code))
        .collect();
    assert!(consts.contains(&7), "{consts:?}");
    assert!(!consts.contains(&22), "{consts:?}");
    if let Some(llvm) = common::llvm15() {
        let p = std::env::temp_dir().join(format!("vmmate-air-i1-{}.bc", std::process::id()));
        std::fs::write(&p, &bc).unwrap();
        let out = std::process::Command::new(&llvm.dis)
            .arg(&p)
            .arg("-o")
            .arg("-")
            .output()
            .unwrap();
        let _ = std::fs::remove_file(&p);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn deep_type_chains_are_capped_and_print_on_a_small_stack() {
    let target = AirTarget::default();
    let mut m = air::new_module(&target, "r.metal");
    let mut t = m.float();
    for _ in 1..MAX_TYPE_DEPTH {
        t = m.ptr(t, 0);
    }
    assert!(m.errors.is_empty(), "{:?}", m.errors);
    m.add_global(Global {
        name: "deep".into(),
        ty: t,
        addrspace: 2,
        constant: false,
        init: None,
        linkage: Linkage::External,
        align: Some(8),
        unnamed_addr: false,
    });
    let text = std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || vmmate_air::text::print(&m))
        .unwrap()
        .join()
        .unwrap();
    assert!(text.contains(&"*".repeat(MAX_TYPE_DEPTH as usize - 1)));

    let mut m = air::new_module(&target, "r.metal");
    let mut t = m.float();
    for _ in 0..70_000 {
        t = m.ptr(t, 1);
    }
    assert!(m.errors.iter().any(|e| e.contains("nests too deeply")));
    assert!(m.types.len() < 3 * MAX_TYPE_DEPTH as usize);
}

#[test]
fn argument_sizes_of_2_gib_are_refused() {
    let target = AirTarget::default();
    let sig = |elem| KernelSig {
        name: "k".into(),
        args: vec![KernelArg::Buffer {
            name: "b".into(),
            elem,
            type_name: "char".into(),
            addrspace: AddrSpace::Device,
            access: Access::ReadWrite,
            location: 0,
        }],
        ..Default::default()
    };
    let mut m = air::new_module(&target, "r.metal");
    let i8t = m.i8();
    let fits = m.array((1 << 31) - 1, i8t);
    air::define_kernel(&mut m, &sig(fits));
    assert!(
        !m.errors.iter().any(|e| e.contains("2 GiB")),
        "{:?}",
        m.errors
    );

    let mut m = air::new_module(&target, "r.metal");
    let i8t = m.i8();
    let huge = m.array(1 << 31, i8t);
    air::define_kernel(&mut m, &sig(huge));
    assert!(
        m.errors.iter().any(|e| e.contains("2 GiB")),
        "{:?}",
        m.errors
    );
    assert!(m.verify().is_err());
}
