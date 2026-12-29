//! The pre-launch shader replay's executor side (`Ext::ShaderReplay`, `VMMATE_SHADER_REPLAY_RUN=1`;
//! docs/designs/shader-replay.md).
//!
//! A replay run is a headless process in the title's own environment (the controller's
//! `rundll32 vmmate_d3d.dll,VmmateShaderReplay`), attached through `magic_gpu_attach` like the
//! app, so its Metal compiles land in the cache the app's next launch reads. Its executor got the
//! store's manifest as `seed.vpm` (the prewarm's pending entries) and the store's shader pack as
//! `replay.vpb`. On `Ext::ShaderReplay` it creates the seed's input layouts and then every shader
//! of the pack, in the pack's order (the app's first use), through the app's own paths
//! ([`Executor::input_layout`], `Shaders::create`, [`Executor::shader_created`]): each seed
//! entry becomes a prewarm job as its last shader arrives, and the prewarm workers (utility QoS)
//! build it; compute shaders build through the seed's compute list. The executor thread itself
//! runs at utility QoS meanwhile. It returns when the queue drained, when `replay.stop` appears
//! (the controller writes it when a game starts) or after [`MAX_REPLAY`], and writes
//! `replay.out` with the `replay:` line.

use crate::{ExecError, Executor};
use std::path::Path;
use std::time::{Duration, Instant};
use vmmate_gpucmd::shaderpack::{self, ReplayLine};

/// How often the drain and the stop file are checked.
const POLL: Duration = Duration::from_millis(100);
/// Longest replay (the controller's run timeout is longer, so the line is always written).
pub(crate) const MAX_REPLAY: Duration = Duration::from_secs(30 * 60);
/// Ids of the replay's shaders (never in the object table; only errors name them).
const REPLAY_IDS: u32 = 0xF000_0000;

/// `VMMATE_SHADER_REPLAY_RUN=1`: this process is the controller's replay run (set only on its
/// command line by the controller; an app never gets it).
pub(crate) fn run_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| vmmate_brand::var("VMMATE_SHADER_REPLAY_RUN").is_ok_and(|v| v == "1"))
}

// <pthread/qos.h>
unsafe extern "C" {
    fn pthread_set_qos_class_self_np(class: libc::qos_class_t, relpri: libc::c_int) -> libc::c_int;
    fn qos_class_self() -> libc::qos_class_t;
}

/// Runs the calling thread at utility QoS until dropped, then at its class before.
struct UtilityQos(libc::qos_class_t);

impl UtilityQos {
    fn enter() -> UtilityQos {
        // SAFETY: both calls only read or set the calling thread's own QoS class.
        unsafe {
            let was = qos_class_self();
            pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
            UtilityQos(was)
        }
    }
}

impl Drop for UtilityQos {
    fn drop(&mut self) {
        // SAFETY: as in enter.
        unsafe { pthread_set_qos_class_self_np(self.0, 0) };
    }
}

/// Reads `<dir>/replay.vpb` (bounded; None: absent, too large or invalid).
fn read_pack(dir: &Path) -> Option<shaderpack::Pack> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(shaderpack::REPLAY_FILE);
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() || m.len() > shaderpack::MAX_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(m.len() as usize);
    f.take(shaderpack::MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    match shaderpack::parse(&bytes, false) {
        Ok((p, _)) => Some(p),
        Err(e) => {
            eprintln!("vmmate-gpu: shader pack {} ignored: {e}", path.display());
            None
        }
    }
}

impl Executor {
    /// Test knob: whether this executor runs `Ext::ShaderReplay` (`VMMATE_SHADER_REPLAY_RUN`).
    #[doc(hidden)]
    pub fn set_shader_replay_run(&mut self, on: bool) {
        self.replay_run = on;
    }

    /// `Ext::ShaderReplay` (see the module docs). Ignored by an executor that is not a replay
    /// run's, or that has no manifest directory.
    pub(crate) fn shader_replay(&mut self) -> Result<(), ExecError> {
        if !self.replay_run {
            return Ok(());
        }
        let Some(dir) = self
            .record
            .as_ref()
            .and_then(|r| r.dir().map(Path::to_path_buf))
        else {
            return Ok(());
        };
        let t0 = Instant::now();
        let _qos = UtilityQos::enter();
        let mut line = ReplayLine::default();
        let stop = dir.join(shaderpack::STOP_FILE);
        let built0 = self.prewarm.as_ref().map_or(0, |p| {
            p.counters.built.load(std::sync::atomic::Ordering::Relaxed)
        });
        let mut created = Vec::new();
        if let Some(pack) = read_pack(&dir)
            && self.prewarm.is_some()
        {
            let layouts = self
                .prewarm
                .as_ref()
                .map(|p| p.pending_layouts())
                .unwrap_or_default();
            for l in layouts {
                let _ = self.input_layout(l.as_ref().clone());
            }
            for (i, s) in pack.shaders.iter().enumerate() {
                if stop.exists() {
                    line.stopped = true;
                    break;
                }
                line.shaders += 1;
                match self
                    .shaders
                    .create(REPLAY_IDS + i as u32, s.stage, &s.bytes)
                {
                    Ok(c) => {
                        self.shader_created(&c);
                        created.push(c);
                    }
                    Err(_) => line.failed += 1,
                }
            }
            while !line.stopped && self.prewarm.as_ref().is_some_and(|p| !p.idle()) {
                if stop.exists() || t0.elapsed() >= MAX_REPLAY {
                    line.stopped = true;
                    break;
                }
                std::thread::sleep(POLL);
            }
        }
        line.libs = created
            .iter()
            .filter_map(|c| c.try_get())
            .filter(|s| s.library_built())
            .count() as u64;
        line.pipes = self.prewarm.as_ref().map_or(0, |p| {
            p.counters.built.load(std::sync::atomic::Ordering::Relaxed)
        }) - built0;
        line.ms = t0.elapsed().as_millis() as u64;
        let text = line.line();
        eprintln!("vmmate-gpu: {text}");
        // never through a link the guest left in the directory
        let _ = {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(dir.join(shaderpack::OUT_FILE))
                .and_then(|mut f| f.write_all(format!("{text}\n").as_bytes()))
        };
        Ok(())
    }
}
