//! 64 UAVs per stage (docs/designs/dxil.md section 10): the 48-UAV probe
//! (crates/vmmate-dxil/tests/probes/sm60_uav64_cs: raw u0-u19, typed RWTexture2D<float4>
//! u20-u47) with the register map vmmate-d3d attaches under a space-0 root signature
//! (vmmate-d3d12 `layout::identity_layout_binds_64_uavs_through_the_map`): raw u0-u15 at UAV
//! slots 0-15, typed u20-u35 at 16-31, raw u16-u19 and typed u36-u47 through heap records
//! (tables 0-3 and 4-15). Every UAV is read once and the output went through a heap record, so
//! each binding kind is checked by the exact bytes read back.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::slotmap::{Entry, HEAP_TABLE, attach};
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const CS: u32 = 10;
const BUF: u32 = 100; // raw buffer of u# at BUF + #, its UAV view at BUF + 100 + #
const TEX: u32 = 300; // texture of u# at TEX + #, its UAV view at TEX + 100 + #
const HEAP: u32 = 900;
const OFF: u64 = 1 << 20;
const RGBA32F: u32 = 2;
const R32_TYPELESS: u32 = 39;

fn slot_of(n: u32) -> u32 {
    match n {
        0..16 => n,
        16..20 => HEAP_TABLE | (n - 16),
        20..36 => 16 + (n - 20),
        _ => HEAP_TABLE | (n - 36 + 4),
    }
}

fn view(n: u32) -> u32 {
    if n < 20 { BUF + 100 + n } else { TEX + 100 + n }
}

fn readback(rig: &mut Rig, resource: u32, len: u64) -> Vec<u32> {
    let range = OFF as usize..(OFF + len) as usize;
    rig.heap[range.clone()].fill(0xcd);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.p.completed_fence(), fence);
    rig.heap[range]
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

#[test]
fn forty_eight_uavs_bind_through_slots_and_heap_records() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    rig.heap = vec![0; 4 << 20];
    let map: Vec<Entry> = (0..48)
        .map(|n| Entry {
            class: 1,
            space: 0,
            lower: n,
            count: 1,
            slot: slot_of(n),
        })
        .collect();
    let cso = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../vmmate-dxil/tests/probes/sm60_uav64_cs.cso"
    ))
    .unwrap();
    let cs = attach(&cso, &map).unwrap();
    // raw u#: 16 words of # + 1 (b0: 8 words of 1, then the output words)
    let raw: Vec<Vec<u8>> = (0..20u32)
        .map(|n| {
            (0..16u32)
                .flat_map(|i| (if n == 0 && i >= 8 { 0 } else { n + 1 }).to_le_bytes())
                .collect()
        })
        .collect();
    // typed u#: 8x8 RGBA32F texels (one per thread) of (# - 19, 0, 0, 0); u47 (the output) zero
    let texels: Vec<Vec<u8>> = (20..48u32)
        .map(|n| {
            let x = if n == 47 { 0.0f32 } else { (n - 19) as f32 };
            [x, 0.0, 0.0, 0.0]
                .iter()
                .flat_map(|f| f.to_bits().to_le_bytes())
                .cycle()
                .take(8 * 8 * 16)
                .collect()
        })
        .collect();
    let mut cmds: Vec<Any<'_>> = vec![
        Cmd::CreateShader {
            id: CS,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&cs),
        }
        .into(),
    ];
    for (n, init) in (0u32..).zip(&raw) {
        cmds.push(
            Cmd::CreateBuffer {
                id: BUF + n,
                desc: BufferDesc {
                    size: init.len() as u32,
                    bind_flags: 0x80,
                    ..Default::default()
                },
                init: Data::Inline(init),
            }
            .into(),
        );
        cmds.push(
            Ext::CreateUnorderedAccessView {
                id: view(n),
                desc: UavDesc {
                    resource: BUF + n,
                    format: R32_TYPELESS,
                    dimension: 1,
                    mip: 0,
                    first: 0,
                    count: 16,
                    flags: 1,
                },
            }
            .into(),
        );
    }
    for (n, init) in (20u32..).zip(&texels) {
        cmds.push(
            Cmd::CreateTexture2D {
                id: TEX + n,
                desc: Texture2DDesc {
                    bind_flags: 0x8 | 0x80,
                    ..tex_desc(RGBA32F, 8, 8)
                },
                row_pitch: 8 * 16,
                init: Data::Inline(init),
            }
            .into(),
        );
        cmds.push(
            Ext::CreateUnorderedAccessView {
                id: view(n),
                desc: UavDesc {
                    resource: TEX + n,
                    format: RGBA32F,
                    dimension: 4,
                    mip: 0,
                    first: 0,
                    count: 1,
                    flags: 0,
                },
            }
            .into(),
        );
    }
    cmds.push(
        Ext::DescriptorHeap {
            id: HEAP,
            count: 32,
            samplers: false,
        }
        .into(),
    );
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    // heap table t's record is record t
    let records: Vec<u32> = (16..20)
        .chain(36..48)
        .flat_map(|n| [heap_record::UAV, view(n), 0, 0])
        .collect();
    let bases: Vec<u32> = (0..16).collect();
    let slots: Vec<u32> = (0..16).chain(20..36).map(view).collect();
    rig.exec_cmds(&[
        Ext::HeapWrite {
            heap: HEAP,
            first: 0,
            entries: List::Slice(&records),
        }
        .into(),
        Ext::SetComputeShader { shader: CS }.into(),
        Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Compute,
            start_slot: 0,
            views: List::Slice(&slots),
            counts: List::Slice(&[]),
        }
        .into(),
        Ext::HeapTables {
            stage: ShaderStage::Compute,
            res: HEAP,
            smp: 0,
            bases: List::Slice(&bases),
        }
        .into(),
        Any::from(Ext::Dispatch { x: 1, y: 1, z: 1 }),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    // s = 1 + 2 + .. + 20 = 210 (every raw UAV); c.x = 1 + .. + 27 = 378 (typed u20-u46)
    let b0 = readback(&mut rig, BUF, 64);
    assert_eq!(b0[..8], [1; 8]);
    assert_eq!(b0[8..], [210; 8]);
    let t47 = readback(&mut rig, TEX + 47, 8 * 8 * 16);
    let want: Vec<u32> = [588.0f32, 210.0, 210.0, 210.0]
        .iter()
        .map(|f| f.to_bits())
        .cycle()
        .take(8 * 8 * 4)
        .collect();
    assert_eq!(t47, want);
}
