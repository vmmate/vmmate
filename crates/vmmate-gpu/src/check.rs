//! Differential check of the executor's own optimisations (`VMMATE_GPU_PASSCHECK=<n>`,
//! or every Present with `VMMATE_GPU_PASSOPT=verify`; debugging only): a second executor
//! with the render-pass churn and tile-traffic reductions off (`passes`, `tbdr`) that encodes everything on its own thread (no `encode` jobs) runs the same command stream on its own objects; at every n-th `Present`
//! both wait for the GPU and the presented textures are compared byte for byte. The stream is
//! deterministic, so any difference is a bug in a reduction. Results go to stderr: the
//! first mismatches, then a summary every 100 Presents. Doubles GPU and CPU work.

use crate::{Executor, Heap, Object};
use vmmate_gpucmd::{Any, Cmd};

pub(crate) struct Check {
    shadow: Box<Executor>,
    every: u64,
    presents: u64,
    pub(crate) compared: u64,
    pub(crate) differ: u64,
    main_px: Vec<u8>,
    shadow_px: Vec<u8>,
}

/// The shadow's Presents go nowhere (only compared).
struct Discard;

impl crate::Sink for Discard {
    fn present(&mut self, _: &crate::Frame<'_>) {}
    fn target(&mut self, _: &crate::PresentInfo) -> crate::Target {
        crate::Target::Skip
    }
}

impl Check {
    pub(crate) fn from_env() -> Option<Check> {
        // `VMMATE_GPU_PASSOPT=verify` (`tbdr`): every Present.
        let verify = crate::tbdr::Mode::from_env() == crate::tbdr::Mode::Verify;
        let every: u64 = match vmmate_brand::var("VMMATE_GPU_PASSCHECK").ok() {
            Some(v) => v.parse().ok()?,
            None if verify => 1,
            None => return None,
        };
        if every == 0 {
            return None;
        }
        let mut shadow = Executor::system_default().ok()?;
        shadow.set_pass_churn(false, false, false);
        shadow.set_passopt(false);
        shadow.set_clear_elide(false);
        shadow.set_tbdr_cover(crate::CoverMode::Off);
        shadow.set_lazy_depth(false);
        shadow.set_error_hook(Box::new(|_| {}));
        eprintln!("vmmate-gpu: passcheck on (a second executor without pass reductions)");
        Some(Check {
            shadow: Box::new(shadow),
            every,
            presents: 0,
            compared: 0,
            differ: 0,
            main_px: Vec::new(),
            shadow_px: Vec::new(),
        })
    }

    /// Runs `cmd` on the shadow (its Readbacks see a read-only heap: they fail there).
    pub(crate) fn exec(&mut self, cmd: Any<'_>, heap: &[u8]) {
        let s = &mut self.shadow;
        match cmd {
            Any::Core(c) => {
                if let Err(e) = s.exec(c, heap, &mut Discard) {
                    s.report(e);
                }
            }
            Any::Ext(c) => {
                if let Err(e) = s.exec_ext(c, &mut Heap::Ro(heap)) {
                    s.report(e);
                }
            }
        }
        // the shadow has no drain end: an Execute12 held for coalescing runs now
        if let Err(e) = s.flush_exec12() {
            s.report(e);
        }
        // Its fences are never reported anywhere.
        if matches!(cmd, Any::Core(Cmd::Fence { .. })) {
            s.retire();
            s.pending.clear();
        }
    }

    /// After both executed a Present of `texture`: compare what they present.
    pub(crate) fn compare(&mut self, main: &mut Executor, texture: u32) {
        self.presents += 1;
        if !self.presents.is_multiple_of(self.every) {
            return;
        }
        let read = |e: &mut Executor, out: &mut Vec<u8>| -> Option<()> {
            e.flush_clears();
            e.sync(0, crate::SyncCause::Other).ok()?;
            let t = match e.objects.get(&texture)? {
                Object::Texture(t, _) => t.clone(),
                Object::View(v) => v.texture.clone(),
                _ => return None,
            };
            if t.samples() != 1 || t.format().is_depth() {
                return None;
            }
            let (w, h) = (t.width(), t.height());
            let pitch = w as usize * 4;
            out.resize(pitch * h as usize, 0);
            t.read((0, 0, w, h), out, pitch).ok()
        };
        let (mut a, mut b) = (
            std::mem::take(&mut self.main_px),
            std::mem::take(&mut self.shadow_px),
        );
        if read(main, &mut a).is_some() && read(&mut self.shadow, &mut b).is_some() {
            self.compared += 1;
            if a != b {
                self.differ += 1;
                if self.differ <= 5 {
                    let n = a.iter().zip(&b).filter(|(x, y)| x != y).count();
                    eprintln!(
                        "vmmate-gpu: passcheck: present {} differs ({n} of {} bytes)",
                        self.presents,
                        a.len()
                    );
                }
            }
            if self.compared.is_multiple_of(100) {
                eprintln!(
                    "vmmate-gpu: passcheck: {} presents compared, {} differ",
                    self.compared, self.differ
                );
            }
        }
        (self.main_px, self.shadow_px) = (a, b);
    }
}
