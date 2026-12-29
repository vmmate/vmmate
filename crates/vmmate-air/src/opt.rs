//! Function-local clean-up for front ends that build SSA on the fly (BET-SHADER C2, DXBC to
//! AIR): trivial-phi removal (Braun et al., "Simple and Efficient Construction of SSA Form",
//! CC 2013), dead-code elimination and compaction. Each pass is linear in the body (phi removal
//! iterates to a fixpoint) and leaves a body that Module::verify accepts.

use crate::ir::{Attr, Body, EnumAttr, FuncId, Inst, InstId, Module, Value};
use std::collections::HashMap;

/// Run every pass on function f; returns the number of instructions removed.
pub fn simplify(m: &mut Module, f: FuncId) -> usize {
    let pure: Vec<bool> = m
        .functions
        .iter()
        .map(|f| {
            f.attrs
                .func
                .attrs()
                .iter()
                .any(|a| matches!(a, Attr::Enum(EnumAttr::ReadNone)))
        })
        .collect();
    let Some(body) = m
        .functions
        .get_mut(f.0 as usize)
        .and_then(|f| f.body.as_mut())
    else {
        return 0;
    };
    let removed = remove_trivial_phis(body) + dce(body, &pure);
    compact(body);
    removed
}

fn resolve(repl: &HashMap<InstId, Value>, mut v: Value) -> Value {
    for _ in 0..=repl.len() {
        match v {
            Value::Inst(i) => match repl.get(&i) {
                Some(&n) => v = n,
                None => break,
            },
            _ => break,
        }
    }
    v
}

/// Replace each phi whose incoming values are one value besides itself by that value. A phi
/// that names only itself stays (it is undef, and verify accepts it).
pub fn remove_trivial_phis(body: &mut Body) -> usize {
    let mut repl: HashMap<InstId, Value> = HashMap::new();
    loop {
        let mut changed = false;
        for (k, d) in body.insts.iter().enumerate() {
            let me = InstId(k as u32);
            let Inst::Phi { incoming } = &d.inst else {
                continue;
            };
            if repl.contains_key(&me) {
                continue;
            }
            let mut same = None;
            let mut trivial = true;
            for (v, _) in incoming {
                let v = resolve(&repl, *v);
                if v == Value::Inst(me) || Some(v) == same {
                    continue;
                }
                if same.is_some() {
                    trivial = false;
                    break;
                }
                same = Some(v);
            }
            if let (true, Some(s)) = (trivial, same) {
                repl.insert(me, s);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    if repl.is_empty() {
        return 0;
    }
    for d in &mut body.insts {
        d.inst.for_each_operand_mut(|v| *v = resolve(&repl, *v));
    }
    for b in &mut body.blocks {
        b.insts.retain(|i| !repl.contains_key(i));
    }
    repl.len()
}

fn has_effect(i: &Inst, pure: &[bool]) -> bool {
    match i {
        Inst::Call { callee, .. } => !pure.get(callee.0 as usize).copied().unwrap_or(false),
        Inst::Store { .. } | Inst::Load { volatile: true, .. } => true,
        _ => i.is_terminator(),
    }
}

/// Remove placed instructions that have no effect and feed nothing that does. pure[f] marks
/// functions whose calls have no effect (readnone).
pub fn dce(body: &mut Body, pure: &[bool]) -> usize {
    let n = body.insts.len();
    let mut live = vec![false; n];
    let mut work = Vec::new();
    for b in &body.blocks {
        for &i in &b.insts {
            if body
                .insts
                .get(i.0 as usize)
                .is_some_and(|d| has_effect(&d.inst, pure))
                && !live[i.0 as usize]
            {
                live[i.0 as usize] = true;
                work.push(i.0 as usize);
            }
        }
    }
    while let Some(i) = work.pop() {
        for v in body.insts[i].inst.operands() {
            if let Value::Inst(j) = v
                && let Some(l) = live.get_mut(j.0 as usize)
                && !*l
            {
                *l = true;
                work.push(j.0 as usize);
            }
        }
    }
    let mut removed = 0;
    for b in &mut body.blocks {
        let before = b.insts.len();
        b.insts
            .retain(|i| live.get(i.0 as usize).copied().unwrap_or(true));
        removed += before - b.insts.len();
    }
    removed
}

/// Drop instructions no block places and renumber the rest in block order.
pub fn compact(body: &mut Body) {
    let n = body.insts.len();
    let mut new_id = vec![u32::MAX; n];
    let mut order = Vec::with_capacity(n);
    for b in &body.blocks {
        for &i in &b.insts {
            if let Some(slot) = new_id.get_mut(i.0 as usize)
                && *slot == u32::MAX
            {
                *slot = order.len() as u32;
                order.push(i.0 as usize);
            }
        }
    }
    if order.len() == n && order.iter().enumerate().all(|(k, &i)| k == i) {
        return;
    }
    let mut slots: Vec<_> = std::mem::take(&mut body.insts)
        .into_iter()
        .map(Some)
        .collect();
    body.insts = order.iter().filter_map(|&i| slots[i].take()).collect();
    let remap = |v: &mut Value| {
        if let Value::Inst(i) = v
            && let Some(&k) = new_id.get(i.0 as usize)
            && k != u32::MAX
        {
            *i = InstId(k);
        }
    };
    for d in &mut body.insts {
        d.inst.for_each_operand_mut(remap);
    }
    for b in &mut body.blocks {
        for i in &mut b.insts {
            *i = InstId(new_id[i.0 as usize]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::air::{self, AirTarget, KernelSig};
    use crate::bitcode::{self, BitcodeOptions};

    #[test]
    fn loop_invariant_phi_and_dead_code_go() {
        let target = AirTarget::default();
        let mut m = air::new_module(&target, "opt.metal");
        let f = air::define_kernel(
            &mut m,
            &KernelSig {
                name: "k".into(),
                ..Default::default()
            },
        );
        let (seven, one, t) = (m.const_u32(7), m.const_u32(1), m.const_bool(true));
        let i32t = m.i32();
        let mut b = m.builder(f);
        let entry = b.add_block("entry");
        let body = b.add_block("loop");
        let exit = b.add_block("exit");
        b.position_at_end(entry);
        b.br(body);
        b.position_at_end(body);
        let p = b.phi(i32t);
        let q = b.phi(i32t);
        let dead = b.add(p, one);
        let _dead2 = b.add(dead, q);
        b.add_incoming(p, seven, entry);
        b.add_incoming(p, p, body);
        b.add_incoming(q, p, entry);
        b.add_incoming(q, q, body);
        b.cond_br(t, body, exit);
        b.position_at_end(exit);
        b.ret(None);
        assert!(m.verify().is_ok(), "{:?}", m.errors);
        assert_eq!(simplify(&mut m, f), 4);
        assert!(m.verify().is_ok(), "{:?}", m.verify());
        let body = m.functions[f.0 as usize].body.as_ref().unwrap();
        assert_eq!(body.insts.len(), 3);
        assert!(
            !body
                .insts
                .iter()
                .any(|d| matches!(d.inst, Inst::Phi { .. }))
        );
        bitcode::write(&m, &BitcodeOptions::default()).unwrap();
    }

    #[test]
    fn a_real_phi_and_its_users_stay() {
        let target = AirTarget::default();
        let mut m = air::new_module(&target, "opt.metal");
        let i32t = m.i32();
        let f = air::define_kernel(
            &mut m,
            &KernelSig {
                name: "k".into(),
                ..Default::default()
            },
        );
        let (zero, one, t) = (m.const_u32(0), m.const_u32(1), m.const_bool(true));
        let mut b = m.builder(f);
        let entry = b.add_block("entry");
        let lp = b.add_block("loop");
        let exit = b.add_block("exit");
        b.position_at_end(entry);
        b.br(lp);
        b.position_at_end(lp);
        let i = b.phi(i32t);
        let next = b.add(i, one);
        b.add_incoming(i, zero, entry);
        b.add_incoming(i, next, lp);
        b.cond_br(t, lp, exit);
        b.position_at_end(exit);
        b.ret(None);
        assert_eq!(
            remove_trivial_phis(m.functions[f.0 as usize].body.as_mut().unwrap()),
            0
        );
        assert_eq!(simplify(&mut m, f), 2);
        assert!(m.verify().is_ok());
    }
}
