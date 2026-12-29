//! Pre-launch shader replay (docs/designs/shader-replay.md): a replay run's executor, given a
//! recorded manifest as its seed and the shaders as `replay.vpb`, builds the seed's pipelines
//! with no app command but `Ext::ShaderReplay`, writes the `replay:` line, and stops on
//! `replay.stop`; an executor that is not a replay run's ignores the command.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::path::{Path, PathBuf};
use vmmate_gpucmd::Ext;
use vmmate_gpucmd::cmd::ShaderStage;
use vmmate_gpucmd::manifest::Manifest;
use vmmate_gpucmd::shaderpack::{self, ReplayLine};

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmmate-replay-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The canned scene's manifest, as a first run records it.
fn recorded() -> Manifest {
    let dir = tmp("record");
    {
        let mut rig = Rig::new();
        rig.exec.set_pipeline_manifest(Some(&dir), None);
        let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
        let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
        rig.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
        rig.exec_cmds(&frame_cmds(&floats(&[0.1, 0.2, 0.3, 0.0])));
        assert_eq!(rig.take_errors(), vec![]);
    }
    let mut m = Manifest::default();
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        if e.path().extension().is_some_and(|x| x == "vpm") {
            m.merge(&Manifest::parse(&std::fs::read(e.path()).unwrap()).unwrap());
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(m.pipelines.len(), 1, "the canned scene builds one pipeline");
    m
}

fn replay_dir(name: &str) -> PathBuf {
    let dir = tmp(name);
    let mut pack = shaderpack::header().to_vec();
    assert!(shaderpack::push_record(
        &mut pack,
        ShaderStage::Vertex,
        &vertex_shader()
    ));
    assert!(shaderpack::push_record(
        &mut pack,
        ShaderStage::Pixel,
        &pixel_shader()
    ));
    std::fs::write(dir.join(shaderpack::REPLAY_FILE), pack).unwrap();
    dir
}

fn replay(dir: &Path, seed: &Manifest, run: bool) -> Option<ReplayLine> {
    let mut rig = Rig::new();
    rig.exec.set_pipeline_manifest(Some(dir), Some(seed));
    rig.exec.set_shader_replay_run(run);
    rig.exec_cmds(&[Ext::ShaderReplay]);
    assert_eq!(rig.take_errors(), vec![]);
    let s = std::fs::read_to_string(dir.join(shaderpack::OUT_FILE)).ok()?;
    ReplayLine::parse(s.lines().next()?)
}

#[test]
fn a_replay_builds_the_seed_from_the_pack_alone() {
    vmmate_gpulock::gpu_test_guard!();
    let seed = recorded();
    let dir = replay_dir("builds");
    let l = replay(&dir, &seed, true).expect("replay.out");
    assert_eq!((l.shaders, l.failed, l.stopped), (2, 0, false), "{l:?}");
    assert_eq!(l.pipes, 1, "{l:?}");
    assert!(l.libs >= 1, "{l:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_replay_stops_on_the_stop_file_and_other_executors_ignore_it() {
    vmmate_gpulock::gpu_test_guard!();
    let seed = recorded();
    let dir = replay_dir("stops");
    std::fs::write(dir.join(shaderpack::STOP_FILE), b"stop\n").unwrap();
    let l = replay(&dir, &seed, true).expect("replay.out");
    assert!(l.stopped, "{l:?}");
    assert_eq!(l.shaders, 0, "{l:?}");
    let other = replay_dir("ignored");
    assert_eq!(
        replay(&other, &seed, false),
        None,
        "not a replay run: nothing written"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&other);
}
