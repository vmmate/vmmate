//! D3D12 ExecuteIndirect's GPU route with root arguments per record (lane
//! d3d12-indirect-rootargs, docs/designs/d3d12-gpu-indirect.md phase 2): the platform-free
//! glue between the replay (`com/d3d12/list.rs`) and the protocol, shared with its host tests.

use vmmate_d3d12::indirect::{NO_SLOT, ROOT_STAGES, RootOp};
use vmmate_gpucmd::roots::{Kind, Op};

const _: () = assert!(NO_SLOT == vmmate_gpucmd::roots::NO_SLOT);
const _: () = assert!(ROOT_STAGES.len() == vmmate_gpucmd::roots::STAGES);

/// The replay's root ops (`vmmate_d3d12::indirect::root_ops`) as `Ext::IndirectCall` carries
/// them.
pub fn gpucmd_ops(ops: Vec<RootOp>) -> Vec<Op> {
    ops.into_iter()
        .map(|o| Op {
            kind: match o.constants {
                Some((dest, num, base)) => Kind::Constants { dest, num, base },
                None => Kind::Cbv,
            },
            at: o.at,
            slots: o.slots,
        })
        .collect()
}
