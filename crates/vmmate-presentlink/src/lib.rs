//! In-process present (PR1, `VMMATE_PRESENT_INPROC=1`, docs/designs/present-inproc.md): the protocol
//! between winemagic's display core (the game process) and the presenter (`vmmate-present`), and the
//! two state machines that drive it. Portable Rust with no Metal or AppKit, so every rule here is tested
//! on Linux; the macOS glue (the `CAContext`, the `CALayerHost`) lives in vmmate-metal,
//! vmmate-display and vmmate-present.
//!
//! - **Offer**: the game process makes a `CAMetalLayer` the root of a remote `CAContext` and writes the
//!   context id into its window's frame header ([`FLAG_LAYER_OFFER`], [`OFFER_OFFSET`]).
//! - **Ack**: the presenter shows the id with a `CALayerHost` and lists it in `<frames>/.hosted` ([`Ack`]),
//!   rewritten every [`HEARTBEAT`].
//! - [`AppLink`] decides per Present whether the image goes to the frame file, the layer, or both;
//!   [`HostLink`] decides per refresh what the presenter hosts.

use std::time::Duration;

pub mod file;

/// Frame header flags bit (offset 96): bytes 124..128 hold a `CAContext` id the presenter may host.
pub const FLAG_LAYER_OFFER: u32 = 8;
/// Frame header offset of the offered context id.
pub const OFFER_OFFSET: usize = 124;

/// The presenter's ack file in the frames directory, and the name it is written under first.
pub const ACK_FILE: &str = ".hosted";
pub const ACK_TMP: &str = ".hosted.tmp";
pub const ACK_MAGIC: &[u8; 4] = b"VMMH";
pub const ACK_VERSION: u32 = 1;
/// Windows one ack lists (the presenter shows at most 64).
pub const MAX_ENTRIES: usize = 64;
const ACK_HEAD: usize = 24;
const ACK_ENTRY: usize = 16;
/// Largest ack file a reader accepts.
pub const ACK_MAX_BYTES: usize = ACK_HEAD + MAX_ENTRIES * ACK_ENTRY;

/// How often the presenter rewrites the ack (its heartbeat).
pub const HEARTBEAT: Duration = Duration::from_millis(250);
/// An ack older than this means no live presenter: the app goes back to frame copies (2 s: a
/// presenter's main thread under load 30+ misses a 250 ms heartbeat now and then).
pub const ACK_STALE: Duration = Duration::from_secs(2);
/// A withdrawn offer's layer and context live this much longer, so the presenter, which unhosts at
/// its next relist, never shows a dead context (a blank window).
pub const DRAIN: Duration = Duration::from_millis(500);
/// A frame file replaced (a resize) loses its header's offer until the app's next Present writes it
/// again: the presenter keeps the host this long before it unhosts.
pub const REPLACED_GRACE: Duration = Duration::from_secs(1);
/// How long an offer waits for its ack before the app withdraws it.
pub const OFFER_WAIT: Duration = Duration::from_secs(3);
/// How long a refused offer (no presenter ack) waits before the next one.
pub const RETRY: Duration = Duration::from_secs(30);
/// How long an offer withdrawn because the window stopped being eligible (a clip region, a
/// second swap chain, a staged or multisampled Present) waits before the next one.
pub const REOFFER: Duration = Duration::from_secs(2);
/// Two swap chains presenting into one top-level window within this time of each other make it
/// shared (no in-process layer) until one has presented alone this long ([`SwapChains`]).
pub const SOLE_QUIET: Duration = Duration::from_secs(5);
/// While hosted, the frame file still gets one copy this often (screenshots, a restarted presenter).
pub const FRAME_KEEPALIVE: Duration = Duration::from_secs(1);
/// The app re-reads the ack at most this often.
pub const ACK_POLL: Duration = Duration::from_millis(100);
/// Host changes the presenter makes per window per second (a guest flipping ids cannot make it churn).
pub const HOST_CHANGES_PER_SEC: u32 = 4;

/// `VMMATE_PRESENT_INPROC`'s value: on unless exactly "0" (on by default since the all-on build,
/// docs/release/all-on-switches.md).
pub fn switch_on(v: Option<&str>) -> bool {
    v != Some("0")
}

/// Monotonic nanoseconds, the same clock in every process of the machine (`CLOCK_MONOTONIC`).
pub fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid timespec out-pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

fn ns(d: Duration) -> u64 {
    d.as_nanos().min(u128::from(u64::MAX)) as u64
}

/// The context id a frame header offers: flags word (offset 96) and the word at [`OFFER_OFFSET`].
pub fn offer_of(flags: u32, word: u32) -> Option<u32> {
    (flags & FLAG_LAYER_OFFER != 0 && word != 0).then_some(word)
}

/// The presenter's ack: which windows it hosts, under which context id, and when it last wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ack {
    pub presenter_pid: u32,
    /// [`now_ns`] when written.
    pub heartbeat_ns: u64,
    /// (top-level hwnd, context id), at most [`MAX_ENTRIES`].
    pub hosted: Vec<(u64, u32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckError {
    Short,
    Magic,
    Version,
    Count,
}

impl Ack {
    /// The file's bytes: magic, version, pid, entry count, heartbeat, then 16 bytes per entry
    /// (hwnd u64, id u32, 4 reserved), little-endian. Entries past [`MAX_ENTRIES`] are dropped.
    pub fn encode(&self) -> Vec<u8> {
        let n = self.hosted.len().min(MAX_ENTRIES);
        let mut b = Vec::with_capacity(ACK_HEAD + n * ACK_ENTRY);
        b.extend_from_slice(ACK_MAGIC);
        b.extend_from_slice(&ACK_VERSION.to_le_bytes());
        b.extend_from_slice(&self.presenter_pid.to_le_bytes());
        b.extend_from_slice(&(n as u32).to_le_bytes());
        b.extend_from_slice(&self.heartbeat_ns.to_le_bytes());
        for &(hwnd, id) in &self.hosted[..n] {
            b.extend_from_slice(&hwnd.to_le_bytes());
            b.extend_from_slice(&id.to_le_bytes());
            b.extend_from_slice(&[0; 4]);
        }
        b
    }

    /// Parses [`Ack::encode`]'s bytes; every size is checked (the file is in the guest's directory).
    pub fn decode(b: &[u8]) -> Result<Ack, AckError> {
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let u64_at = |o: usize| u64::from(u32_at(o)) | (u64::from(u32_at(o + 4)) << 32);
        if b.len() < ACK_HEAD {
            return Err(AckError::Short);
        }
        if &b[..4] != ACK_MAGIC {
            return Err(AckError::Magic);
        }
        if u32_at(4) != ACK_VERSION {
            return Err(AckError::Version);
        }
        let n = u32_at(12) as usize;
        if n > MAX_ENTRIES {
            return Err(AckError::Count);
        }
        if b.len() < ACK_HEAD + n * ACK_ENTRY {
            return Err(AckError::Short);
        }
        let hosted = (0..n)
            .map(|i| {
                let o = ACK_HEAD + i * ACK_ENTRY;
                (u64_at(o), u32_at(o + 8))
            })
            .collect();
        Ok(Ack {
            presenter_pid: u32_at(8),
            heartbeat_ns: u64_at(16),
            hosted,
        })
    }

    /// Written within [`ACK_STALE`] of `now` (a heartbeat in the future counts as stale).
    pub fn fresh(&self, now: u64) -> bool {
        self.heartbeat_ns <= now && now - self.heartbeat_ns <= ns(ACK_STALE)
    }

    /// The context id hosted for top-level window `hwnd`.
    pub fn hosted_id(&self, hwnd: u64) -> Option<u32> {
        self.hosted.iter().find(|e| e.0 == hwnd).map(|e| e.1)
    }
}

/// The app's view of the presenter for one window at one Present.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Presenter {
    /// A live presenter wrote an ack within [`ACK_STALE`].
    pub fresh: bool,
    /// The context id it hosts for this window.
    pub hosted: Option<u32>,
}

impl Presenter {
    /// From the newest ack (None: no file, or unreadable) for top-level window `root`.
    pub fn from_ack(ack: Option<&Ack>, root: u64, now: u64) -> Presenter {
        match ack {
            Some(a) if a.fresh(now) => Presenter {
                fresh: true,
                hosted: a.hosted_id(root),
            },
            _ => Presenter::default(),
        }
    }
}

/// Whether a Present may go into an in-process layer at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Eligible {
    /// `VMMATE_PRESENT_INPROC=1`.
    pub switch: bool,
    /// The texture can go to the frame on the GPU (8-bit BGRA/RGBA, single-sampled).
    pub zero_copy: bool,
    /// Not scaled (display mode), not clipped by other windows, not staged.
    pub plain: bool,
    /// The executor runs in this process (no `VMMATE_GPU_PROCESS`).
    pub in_process: bool,
    /// The window already has a winemac layer (that path wins).
    pub other_layer: bool,
    /// The only swap chain presenting into its top-level window.
    pub sole: bool,
}

impl Eligible {
    pub fn all(&self) -> bool {
        self.refusal().is_none()
    }

    /// The first rule that keeps the Present off a layer (None: eligible), named for the
    /// route log ([`WhyLog`]).
    pub fn refusal(&self) -> Option<&'static str> {
        [
            (self.switch, "switch off (VMMATE_PRESENT_INPROC=0)"),
            (self.zero_copy, "not zero-copy (format or multisampled)"),
            (self.plain, GEOMETRY),
            (
                self.in_process,
                "executor in another process (VMMATE_GPU_PROCESS)",
            ),
            (!self.other_layer, "the window has a winemac layer"),
            (self.sole, "a second swap chain presents into the window"),
        ]
        .into_iter()
        .find_map(|(ok, why)| (!ok).then_some(why))
    }
}

/// [`Eligible::refusal`]'s name for `plain`: the caller names the geometry rule that failed.
pub const GEOMETRY: &str = "geometry";

/// `VMMATE_PRESENT_WHY`: the route log (why a window's Presents take the frame route, logged at
/// each change of reason). On with boundary stats (`stats`) or `=1`; `=0` keeps it off.
pub fn why_on(v: Option<&str>, stats: bool) -> bool {
    match v {
        Some("0") => false,
        Some("1") => true,
        _ => stats,
    }
}

/// Lines one process writes to the route log at most (a window flipping between two reasons
/// cannot flood the engine log).
pub const WHY_LINES: u32 = 256;

/// The route log's memory: the reason last logged per window. A line is due only when a window's
/// reason changes (None: it takes a layer), up to [`WHY_LINES`] per process; at most
/// [`MAX_ENTRIES`] windows are remembered (the oldest record goes first).
#[derive(Debug, Default)]
pub struct WhyLog {
    last: Vec<(u64, Option<&'static str>)>,
    lines: u32,
}

/// What [`WhyLog::note`] asks the caller to log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    Quiet,
    /// The window's new reason.
    Line,
    /// The first change past [`WHY_LINES`]: one line saying the log stops here.
    Capped,
}

impl WhyLog {
    /// Records window `root`'s reason now: whether a change is to be logged.
    pub fn note(&mut self, root: u64, why: Option<&'static str>) -> Note {
        match self.last.iter().position(|e| e.0 == root) {
            Some(i) if self.last[i].1 == why => return Note::Quiet,
            Some(i) => self.last[i].1 = why,
            None if why.is_none() => return Note::Quiet,
            None => {
                if self.last.len() >= MAX_ENTRIES {
                    self.last.remove(0);
                }
                self.last.push((root, why));
            }
        }
        if self.lines > WHY_LINES {
            return Note::Quiet;
        }
        self.lines += 1;
        if self.lines > WHY_LINES {
            Note::Capped
        } else {
            Note::Line
        }
    }
}

/// Where one Present goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The frame file only (the path before PR1).
    Frame,
    /// The layer and the frame file.
    Both,
    /// The layer only.
    Layer,
}

/// A link transition (counted in `present_link`, logged).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A layer and context were made and offered.
    Offer,
    /// The presenter hosts the offer.
    Host,
    /// The ack went stale or dropped the id: frame copies again until it is back.
    Stale,
    /// No ack within [`OFFER_WAIT`]: offer withdrawn.
    Refuse,
    /// The window stopped being eligible: offer withdrawn.
    Withdraw,
    /// The layer or context could not be made: never again for this window.
    Fail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Offered {
        id: u32,
        since: u64,
    },
    Hosted {
        id: u32,
        frame_at: u64,
    },
    /// The offer is withdrawn; the layer and context are released at `release_at`, the next offer
    /// may start at `retry_at`.
    Draining {
        release_at: u64,
        retry_at: u64,
    },
    Refused {
        until: u64,
    },
    Failed,
}

/// What [`AppLink::step`] asks of the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub action: Action,
    pub event: Option<Event>,
    /// Clear the offer from the frame header (the presenter unhosts at its next relist).
    pub withdraw: bool,
    /// Release the layer and context.
    pub release: bool,
}

impl Step {
    fn new(action: Action, event: Option<Event>) -> Step {
        Step {
            action,
            event,
            withdraw: false,
            release: false,
        }
    }

    fn withdrawn(event: Event) -> Step {
        Step {
            withdraw: true,
            ..Step::new(Action::Frame, Some(event))
        }
    }
}

/// One window's in-process link on the app side (docs/designs/present-inproc.md, App side).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppLink {
    pub state: State,
}

impl Default for AppLink {
    fn default() -> Self {
        AppLink { state: State::Idle }
    }
}

impl AppLink {
    /// The context id this window offers now (written into its frame header).
    pub fn offered(&self) -> Option<u32> {
        match self.state {
            State::Offered { id, .. } | State::Hosted { id, .. } => Some(id),
            _ => None,
        }
    }

    /// Decides one Present at `now` ([`now_ns`]). `create` makes the layer and context and returns
    /// the context id (None: failed); it is called only when an offer starts.
    pub fn step(
        &mut self,
        now: u64,
        e: Eligible,
        p: Presenter,
        create: impl FnOnce() -> Option<u32>,
    ) -> Step {
        let ok = e.all();
        let drain = |retry: Duration| State::Draining {
            release_at: now.saturating_add(ns(DRAIN)),
            retry_at: now.saturating_add(ns(retry)),
        };
        match self.state {
            State::Failed => Step::new(Action::Frame, None),
            State::Draining { .. } => Step {
                release: self.expire(now),
                ..Step::new(Action::Frame, None)
            },
            State::Refused { until } if now < until => Step::new(Action::Frame, None),
            State::Refused { .. } => {
                self.state = State::Idle;
                self.step(now, e, p, create)
            }
            State::Offered { .. } | State::Hosted { .. } if !ok => {
                self.state = drain(REOFFER);
                Step::withdrawn(Event::Withdraw)
            }
            State::Idle if !ok || !p.fresh => Step::new(Action::Frame, None),
            State::Idle => match create() {
                Some(id) if id != 0 => {
                    self.state = State::Offered { id, since: now };
                    Step::new(Action::Both, Some(Event::Offer))
                }
                _ => {
                    self.state = State::Failed;
                    Step {
                        release: true,
                        ..Step::new(Action::Frame, Some(Event::Fail))
                    }
                }
            },
            State::Offered { id, .. } if p.fresh && p.hosted == Some(id) => {
                self.state = State::Hosted { id, frame_at: now };
                Step::new(Action::Layer, Some(Event::Host))
            }
            State::Offered { since, .. } if now.saturating_sub(since) >= ns(OFFER_WAIT) => {
                self.state = drain(RETRY);
                Step::withdrawn(Event::Refuse)
            }
            State::Offered { .. } => Step::new(Action::Both, None),
            State::Hosted { id, .. } if !p.fresh || p.hosted != Some(id) => {
                self.state = State::Offered { id, since: now };
                Step::new(Action::Both, Some(Event::Stale))
            }
            State::Hosted { id, frame_at }
                if now.saturating_sub(frame_at) >= ns(FRAME_KEEPALIVE) =>
            {
                self.state = State::Hosted { id, frame_at: now };
                Step::new(Action::Both, None)
            }
            State::Hosted { .. } => Step::new(Action::Layer, None),
        }
    }

    /// A Draining link past its release time becomes Refused until its retry time. True: the caller
    /// releases the layer and context now (called by each Present and by a timer [`DRAIN`] after a
    /// withdraw, so a paused game does not hold them).
    pub fn expire(&mut self, now: u64) -> bool {
        match self.state {
            State::Draining {
                release_at,
                retry_at,
            } if now >= release_at => {
                self.state = State::Refused { until: retry_at };
                true
            }
            _ => false,
        }
    }

    /// Why this window's Present (after [`Self::step`] with `e` and `p`) is not on a hosted layer;
    /// None once hosted.
    pub fn why(&self, e: &Eligible, p: &Presenter) -> Option<&'static str> {
        match self.state {
            State::Hosted { .. } => None,
            _ if !e.all() => e.refusal(),
            State::Failed => Some("no layer or remote context on this system"),
            State::Draining { .. } | State::Refused { .. } => {
                Some("offer refused or withdrawn, waiting to offer again")
            }
            State::Idle if !p.fresh => Some("no presenter (no fresh ack, no doorbell reader)"),
            State::Idle => Some("idle"),
            State::Offered { .. } => Some("offered, waiting for the presenter's ack"),
        }
    }

    /// The window goes away: whether a layer and context are still held (release them).
    pub fn holds_layer(&self) -> bool {
        matches!(
            self.state,
            State::Offered { .. } | State::Hosted { .. } | State::Draining { .. }
        )
    }
}

/// The swap chains presenting into one top-level window. A second swap chain presenting within
/// [`SOLE_QUIET`] of another makes the window shared until one has presented alone for
/// [`SOLE_QUIET`], so two swap chains in one window never cycle offers (a context, layer and feed
/// thread every few seconds, and flicker), while a swap chain whose window was recreated gets its
/// layer back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwapChains {
    /// The last swap chain window that presented and when.
    last: Option<(u64, u64)>,
    shared_until: u64,
}

impl SwapChains {
    /// Records a Present of swap chain window `hwnd` at `now`: whether it is the only one.
    pub fn sole(&mut self, now: u64, hwnd: u64) -> bool {
        if let Some((h, at)) = self.last
            && h != hwnd
            && now.saturating_sub(at) < ns(SOLE_QUIET)
        {
            self.shared_until = now.saturating_add(ns(SOLE_QUIET));
        }
        self.last = Some((hwnd, now));
        !self.shared(now)
    }

    /// Whether the window is shared at `now` (its record must be kept).
    pub fn shared(&self, now: u64) -> bool {
        now < self.shared_until
    }
}

/// The app's cached ack: re-read at most every [`ACK_POLL`].
#[derive(Debug, Default)]
pub struct AckCache {
    read_at: Option<u64>,
    ack: Option<Ack>,
}

impl AckCache {
    /// The newest ack, re-read with `read` when the last read is [`ACK_POLL`] old.
    pub fn get(&mut self, now: u64, read: impl FnOnce() -> Option<Ack>) -> Option<&Ack> {
        if self
            .read_at
            .is_none_or(|t| now < t || now - t >= ns(ACK_POLL))
        {
            self.ack = read();
            self.read_at = Some(now);
        }
        self.ack.as_ref()
    }
}

/// The swap chain's rectangle in its top-level frame's surface (x, y, w, h): the in-process layer's
/// frame. `origin` is the client origin on the screen, `visible` the frame surface's top-left on the
/// screen (header offset 80), `size` the presented size and `surface` the frame's size. None when no
/// pixel of it is on the surface.
pub fn layer_frame(
    origin: (i32, i32),
    visible: (i32, i32),
    size: (u32, u32),
    surface: (u32, u32),
) -> Option<[u32; 4]> {
    let ox = i64::from(origin.0) - i64::from(visible.0);
    let oy = i64::from(origin.1) - i64::from(visible.1);
    let (fw, fh) = (i64::from(surface.0), i64::from(surface.1));
    let l = ox.clamp(0, fw);
    let t = oy.clamp(0, fh);
    let r = (ox + i64::from(size.0)).clamp(l, fw);
    let b = (oy + i64::from(size.1)).clamp(t, fh);
    (r > l && b > t).then(|| {
        [
            ox.max(0) as u32,
            oy.max(0) as u32,
            (r - l) as u32,
            (b - t) as u32,
        ]
    })
}

/// What the presenter does for one window at one refresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostAction {
    None,
    /// Host this context id (replacing any other).
    Host(u32),
    /// Remove the host layer and show the frame again.
    Unhost,
}

/// One window's hosting on the presenter side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostLink {
    pub hosted: Option<u32>,
    second_at: u64,
    changes: u32,
    /// When a replaced frame file was first seen without the offer (a resize).
    missing_at: Option<u64>,
}

impl HostLink {
    /// Decides at `now` from the frame's `offer` ([`offer_of`]) and whether the frame file was replaced since the host started (a resize writes a new file
    /// whose header lacks the offer until the app's next Present). Unhosting is never rate-limited
    /// (it only shows the frame again); hosting is limited to [`HOST_CHANGES_PER_SEC`] per window
    /// and second.
    pub fn step(&mut self, now: u64, offer: Option<u32>, replaced: bool) -> HostAction {
        let want = offer.filter(|&id| id != 0);
        if want.is_some() || self.hosted.is_none() {
            self.missing_at = None;
        }
        if want == self.hosted {
            return HostAction::None;
        }
        let Some(id) = want else {
            if replaced {
                let since = *self.missing_at.get_or_insert(now);
                if now.saturating_sub(since) < ns(REPLACED_GRACE) {
                    return HostAction::None;
                }
            }
            self.missing_at = None;
            self.hosted = None;
            return HostAction::Unhost;
        };
        if now < self.second_at || now - self.second_at >= 1_000_000_000 {
            self.second_at = now;
            self.changes = 0;
        }
        if self.changes >= HOST_CHANGES_PER_SEC {
            return HostAction::None;
        }
        self.changes += 1;
        self.hosted = Some(id);
        HostAction::Host(id)
    }
}

/// The in-process layer's geometry in the host's coordinates: the root of the remote context is
/// placed in pixels with a bottom-left origin (no layer in the chain is geometry-flipped; the
/// presenter's host layer maps pixels to points with a `1 / backingScale` transform). `rect` is
/// [`layer_frame`]'s (x, y, w, h, top-left origin) on a surface `surface_h` pixels high. Returns
/// (x, y, w, h).
pub fn layer_position(rect: [u32; 4], surface_h: u32) -> [f64; 4] {
    let [x, y, w, h] = rect.map(f64::from);
    [x, (f64::from(surface_h) - y - h).max(0.0), w, h]
}

/// A layer cropped to its frame's surface (`VMMATE_PRESENT_INPROC_CROP`, on unless `=0`): `clip` is the part of
/// the image on the surface ([`layer_frame`]'s rect, which the remote context's clipping root
/// covers) and `image` the whole image relative to it (x, y, w, h, top-left origin; x and y are 0 or
/// negative), where the Metal layer sits inside the root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crop {
    pub clip: [u32; 4],
    pub image: [i64; 4],
}

/// [`layer_frame`] for an image that may reach past the surface: None only when no pixel of it is
/// on the surface.
pub fn crop_frame(
    origin: (i32, i32),
    visible: (i32, i32),
    size: (u32, u32),
    surface: (u32, u32),
) -> Option<Crop> {
    let clip = layer_frame(origin, visible, size, surface)?;
    let ox = i64::from(origin.0) - i64::from(visible.0);
    let oy = i64::from(origin.1) - i64::from(visible.1);
    Some(Crop {
        clip,
        image: [
            ox - i64::from(clip[0]),
            oy - i64::from(clip[1]),
            i64::from(size.0),
            i64::from(size.1),
        ],
    })
}

/// Where the Metal layer sits inside the clipping root `clip_h` pixels high, bottom-left origin as
/// [`layer_position`] (not clamped: the layer reaches past the root, which clips it).
pub fn crop_position(image: [i64; 4], clip_h: u32) -> [f64; 4] {
    let [x, y, w, h] = image.map(|v| v as f64);
    [x, f64::from(clip_h) - y - h, w, h]
}

#[cfg(test)]
mod tests;
