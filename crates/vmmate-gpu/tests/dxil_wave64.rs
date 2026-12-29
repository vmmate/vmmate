//! 64-bit wave reductions in DXIL compute shaders (crates/vmmate-dxil/tests/wave64, DXC):
//! Metal has no 64-bit simd reductions, vmmate-dxil builds them from 32-bit ones.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext};

const OFF: u64 = 1 << 20;

#[test]
fn wave_sum_min_max_prefix_of_64_bit_values() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    rig.heap = vec![0; 4 << 20];
    let cs = std::fs::read(format!(
        "{}/../vmmate-dxil/tests/wave64/wave64-cs.cso",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let zeros = [0u8; 39 * 8];
    rig.exec_cmds(&[
        Any::from(Cmd::CreateShader {
            id: 1,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&cs),
        }),
        Cmd::CreateBuffer {
            id: 2,
            desc: BufferDesc {
                size: zeros.len() as u32,
                bind_flags: 0x80,
                structure_stride: 8,
                misc_flags: 0x40, // STRUCTURED
                ..Default::default()
            },
            init: Data::Inline(&zeros),
        }
        .into(),
        Ext::CreateUnorderedAccessView {
            id: 3,
            desc: UavDesc {
                resource: 2,
                format: 0,
                dimension: 1,
                mip: 0,
                first: 0,
                count: 39,
                flags: 0,
            },
        }
        .into(),
        Ext::SetComputeShader { shader: 1 }.into(),
        Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Compute,
            start_slot: 0,
            views: vmmate_gpucmd::List::Slice(&[3]),
            counts: vmmate_gpucmd::List::Slice(&[]),
        }
        .into(),
        Ext::Dispatch { x: 1, y: 1, z: 1 }.into(),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[
        Any::from(Ext::Readback {
            resource: 2,
            subresource: 0,
            src_box: None,
            offset: OFF,
            len: 39 * 8,
            row_pitch: 0,
            depth_pitch: 0,
        }),
        Cmd::Fence { value: fence }.into(),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let got: Vec<u64> = rig.heap[OFF as usize..OFF as usize + 39 * 8]
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let x = |i: u64| (i << 40) + 0xFFFF_FFFF + i;
    let sum = (0..32).fold(0u64, |a, i| a.wrapping_add(x(i)));
    assert_eq!(got[0], sum, "sum");
    assert_eq!(got[1], x(0), "min");
    assert_eq!(got[2], x(31), "max");
    assert_eq!(got[3] as i64, -(x(31) as i64), "signed min");
    assert_eq!(got[36], (0..32).fold(!0u64, |a, i| a & x(i)), "bit and");
    assert_eq!(got[37], (0..32).fold(0u64, |a, i| a | x(i)), "bit or");
    assert_eq!(got[38], (0..32).fold(0u64, |a, i| a ^ x(i)), "bit xor");
    for i in 0..32u64 {
        let p = (0..i).fold(0u64, |a, k| a.wrapping_add(x(k)));
        assert_eq!(got[4 + i as usize], p, "prefix at {i}");
    }
}
