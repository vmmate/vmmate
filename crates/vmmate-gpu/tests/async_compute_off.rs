//! M4: async compute lanes with the switch off (VMMATE_D3D12_ASYNC_COMPUTE=0, the kill form): no
//! second queue, no hello bit, and a lane record is refused as unsupported (the front end sends
//! none to such a consumer). Its own binary: the switch is read when the executor is made.
//!
//! Written on a cloud lane with no Mac: never run there (Mac pass of the AQ1 block).
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::{Any, Ext, hello_flags};

#[test]
fn switch_off_no_lanes_no_hello_bit() {
    vmmate_gpulock::gpu_test_guard!();
    // SAFETY: before this binary's only executor exists; nothing reads it concurrently.
    unsafe { std::env::set_var("VMMATE_D3D12_ASYNC_COMPUTE", "0") };
    let mut rig = Rig::new();
    assert_eq!(rig.exec.gpu_hello().flags & hello_flags::ASYNC_COMPUTE, 0);
    rig.exec_cmds(&[
        Any::from(Ext::QueueLane { lane: 1 }),
        Ext::LaneSignal { lane: 1, point: 1 }.into(),
    ]);
    let errors = rig.take_errors();
    assert_eq!(errors.len(), 2, "{errors:?}");
    let s = rig.stats();
    assert_eq!(
        (s.lane_segments, s.lane_cbs, s.lane_signals, s.lane_waits),
        (0, 0, 0, 0)
    );
}
