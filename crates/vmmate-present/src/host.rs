//! In-process present on the presenter side (PR1, docs/designs/present-inproc.md): a window whose
//! frame offers a `CAContext` id (header flags bit 3) gets a `CALayerHost` over its view, so the
//! window server composites the game's own drawables in place; the presenter's IOSurface stays
//! underneath as the fallback image (the frame still gets a copy a second). What is hosted is
//! published in `<frames>/.hosted` with a heartbeat. The rules (rate limit, resize grace) are
//! vmmate-presentlink's [`HostLink`]. The presenter hosts only with `VMMATE_PRESENT_INPROC=1` in its
//! own environment (inherited from the controller; `follow_hosts` in app.rs), so a guest that writes
//! an offer into its header with the switch off gets nothing hosted. A window whose owner died is
//! dropped by the relist before it gets here.

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2::{msg_send, sel};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use vmmate_presentlink::{Ack, HostAction, HostLink};

/// View height in points, frame size in pixels, pixels per point (across, down).
type Geom = (f64, (u32, u32), (f64, f64));

/// One window's host.
#[derive(Default)]
pub(crate) struct Host {
    pub(crate) link: HostLink,
    layer: Option<Retained<AnyObject>>,
    /// The frame file (dev, inode) the host was made or last confirmed for.
    file: Option<(u64, u64)>,
    /// The geometry last applied.
    geom: Option<Geom>,
    /// No CALayerHost could be made for this window: never acked, never tried again.
    failed: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Transform3D([f64; 16]);

impl Host {
    /// Follows the frame's offer at a relist: `view_layer` is the window view's layer, `frame` the
    /// frame's size in pixels, `scale` pixels per point and `view_h` the view's height in points.
    /// Returns the id the window hosts now.
    #[allow(clippy::too_many_arguments, reason = "one call site, plain values")]
    pub(crate) fn follow(
        &mut self,
        view_layer: *mut AnyObject,
        frames: &Path,
        hwnd: u64,
        offer: Option<u32>,
        frame: (u32, u32),
        scale: (f64, f64),
        view_h: f64,
    ) -> Option<u32> {
        if self.failed {
            return None;
        }
        let now = vmmate_presentlink::now_ns();
        let file = (offer.is_some() || self.link.hosted.is_some())
            .then(|| vmmate_display::frame_seq_id(frames, hwnd).map(|(_, id)| id))
            .flatten();
        let replaced = self.file.is_some() && file != self.file;
        match self.link.step(now, offer, replaced) {
            HostAction::Host(id) => {
                self.remove();
                self.layer = make(view_layer, id);
                if self.layer.is_none() {
                    self.failed = true;
                    self.link.hosted = None;
                    crate::app::diag(&format!("cannot host {hwnd:x}: no CALayerHost"));
                    return None;
                }
                self.file = file;
                self.geom = None;
                crate::app::diag(&format!("hosted {hwnd:x} context {id}"));
            }
            HostAction::Unhost => {
                self.remove();
                self.file = None;
                crate::app::diag(&format!("unhosted {hwnd:x}"));
            }
            HostAction::None => {
                if offer.is_some() && offer == self.link.hosted {
                    self.file = file;
                }
            }
        }
        if let Some(l) = &self.layer {
            let g = (view_h, frame, scale);
            if self.geom != Some(g) {
                place(l, g);
                self.geom = Some(g);
            }
        }
        self.link.hosted
    }

    /// Why `offer` is not hosted after [`Self::follow`] returned `now` (None: it is).
    pub(crate) fn why(&self, offer: u32, now: Option<u32>) -> Option<&'static str> {
        if now == Some(offer) {
            None
        } else if self.failed {
            Some("no CALayerHost on this system")
        } else {
            Some("host changes rate-limited")
        }
    }

    fn remove(&mut self) {
        if let Some(l) = self.layer.take() {
            transaction(|| {
                // SAFETY: -[CALayer removeFromSuperlayer] on the main thread.
                let _: () = unsafe { msg_send![&*l, removeFromSuperlayer] };
            });
        }
        self.geom = None;
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.remove();
    }
}

fn transaction(f: impl FnOnce()) {
    let tx = AnyClass::get(c"CATransaction");
    if let Some(tx) = tx {
        // SAFETY: CATransaction class methods on the main thread.
        unsafe {
            let _: () = msg_send![tx, begin];
            let _: () = msg_send![tx, setDisableActions: true];
        }
    }
    f();
    if let Some(tx) = tx {
        // SAFETY: as above, pairs with the begin.
        let _: () = unsafe { msg_send![tx, commit] };
    }
}

/// A `CALayerHost` for context `id` added on top of `view_layer` (None: no such class on this macOS,
/// or no layer to add it to).
fn make(view_layer: *mut AnyObject, id: u32) -> Option<Retained<AnyObject>> {
    if view_layer.is_null() {
        return None;
    }
    let cls = AnyClass::get(c"CALayerHost")?;
    // instances answer setContextId: (class_respondsToSelector asks for instance methods)
    if !cls.responds_to(sel!(setContextId:)) {
        return None;
    }
    // SAFETY: +[CALayerHost new] returns a +1 layer or nil.
    let host: Option<Retained<AnyObject>> = unsafe { msg_send![cls, new] };
    let host = host?;
    transaction(|| {
        // SAFETY: CALayerHost's contextId (uint32_t) and CALayer's anchorPoint / addSublayer: on
        // the main thread, with a live view layer.
        unsafe {
            let _: () = msg_send![&*host, setContextId: id];
            let _: () = msg_send![&*host, setAnchorPoint: NSPoint::new(0.0, 0.0)];
            let _: () = msg_send![view_layer, addSublayer: &*host];
        }
    });
    Some(host)
}

/// Places the host so the remote layer's pixel coordinates (bottom-left origin, the frame's
/// pixels, docs/designs/present-inproc.md) land on the view: the host is the frame's size in pixels,
/// its top-left on the view's top-left, scaled by `1 / scale`.
fn place(host: &AnyObject, (view_h, (fw, fh), scale): Geom) {
    let one = |s: f64| if s > 0.0 { s } else { 1.0 };
    let (sx, sy) = (one(scale.0), one(scale.1));
    let (fw, fh) = (f64::from(fw), f64::from(fh));
    let mut m = [0.0f64; 16];
    m[0] = 1.0 / sx;
    m[5] = 1.0 / sy;
    m[10] = 1.0;
    m[15] = 1.0;
    let send: unsafe extern "C-unwind" fn() = objc2::ffi::objc_msgSend;
    // SAFETY: objc_msgSend called through the exact signature of -[CALayer setTransform:]
    // (CATransform3D by value).
    let set_transform: unsafe extern "C-unwind" fn(*const AnyObject, Sel, Transform3D) =
        unsafe { std::mem::transmute(send) };
    transaction(|| {
        // SAFETY: CALayer bounds / position / transform setters on the main thread.
        unsafe {
            let _: () = msg_send![host, setBounds: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(fw, fh))];
            let _: () = msg_send![host, setPosition: NSPoint::new(0.0, view_h - fh / sy)];
            set_transform(host, sel!(setTransform:), Transform3D(m));
        }
    });
}

/// The route log on the presenter side (`VMMATE_PRESENT_WHY`, on with boundary stats unless `=0`):
/// why a window's offer is not hosted, logged when the reason changes.
pub(crate) fn log_why(hwnd: u64, why: Option<&'static str>) {
    static ON: OnceLock<bool> = OnceLock::new();
    static LOG: OnceLock<Mutex<vmmate_presentlink::WhyLog>> = OnceLock::new();
    let on = *ON.get_or_init(|| {
        vmmate_presentlink::why_on(
            std::env::var("VMMATE_PRESENT_WHY").ok().as_deref(),
            vmmate_bstats::enabled(),
        )
    });
    if !on {
        return;
    }
    let note = LOG
        .get_or_init(Default::default)
        .lock()
        .map_or(vmmate_presentlink::Note::Quiet, |mut l| l.note(hwnd, why));
    let line = match (note, why) {
        (vmmate_presentlink::Note::Quiet, _) => return,
        (vmmate_presentlink::Note::Capped, _) => format!(
            "present route: log capped at {} lines, quiet from here",
            vmmate_presentlink::WHY_LINES
        ),
        (_, Some(w)) => format!("present route: offer of {hwnd:x} not hosted: {w}"),
        (_, None) => format!("present route: offer of {hwnd:x} hosted"),
    };
    crate::app::diag(&line);
}

/// What the presenter last published, and the directory it writes to.
struct Published {
    dir: Option<OwnedFd>,
    hosted: Vec<(u64, u32)>,
    len: usize,
    beating: bool,
}

fn published() -> &'static Mutex<Published> {
    static P: OnceLock<Mutex<Published>> = OnceLock::new();
    P.get_or_init(|| {
        Mutex::new(Published {
            dir: None,
            hosted: Vec::new(),
            len: 0,
            beating: false,
        })
    })
}

/// Publishes the windows hosted now (after a relist): rewrites the ack when the list changed and
/// starts the heartbeat thread at the first host. Nothing is written before anything is hosted.
pub(crate) fn publish(frames: &Path, mut hosted: Vec<(u64, u32)>) {
    hosted.sort_unstable();
    let Ok(mut p) = published().lock() else {
        return;
    };
    if p.hosted == hosted && (p.beating || hosted.is_empty()) {
        return;
    }
    if p.dir.is_none() {
        p.dir = vmmate_presentlink::file::open_dir(frames).ok();
    }
    let Some(dir) = p.dir.as_ref().map(AsRawFd::as_raw_fd) else {
        return;
    };
    let ack = Ack {
        presenter_pid: std::process::id(),
        heartbeat_ns: vmmate_presentlink::now_ns(),
        hosted: hosted.clone(),
    };
    if hosted.is_empty() {
        vmmate_presentlink::file::remove_ack_at(dir);
    } else if vmmate_presentlink::file::write_ack_at(dir, &ack).is_err() {
        return;
    }
    p.len = ack.encode().len();
    p.hosted = hosted;
    if !p.beating && !p.hosted.is_empty() {
        p.beating = std::thread::Builder::new()
            .name("vmmate-present-ack".into())
            .spawn(heartbeat)
            .is_ok();
    }
}

/// Every [`vmmate_presentlink::HEARTBEAT`]: the heartbeat in place while anything is hosted (a
/// whole rewrite when the file is gone or was replaced).
fn heartbeat() {
    loop {
        std::thread::sleep(vmmate_presentlink::HEARTBEAT);
        let Ok(p) = published().lock() else { return };
        let Some(dir) = p.dir.as_ref().map(AsRawFd::as_raw_fd) else {
            continue;
        };
        if p.hosted.is_empty() {
            continue;
        }
        let now = vmmate_presentlink::now_ns();
        if !vmmate_presentlink::file::write_heartbeat_at(dir, p.len, now) {
            let ack = Ack {
                presenter_pid: std::process::id(),
                heartbeat_ns: now,
                hosted: p.hosted.clone(),
            };
            let _ = vmmate_presentlink::file::write_ack_at(dir, &ack);
        }
    }
}
