//! Composition swap chains (IDXGIFactory2::CreateSwapChainForComposition) for vmmate's
//! compositor (vmmate-dcomp, Windows.UI.Composition; docs/designs/composition.md).
//!
//! A composition swap chain has no window. The compositor attaches it to the window that
//! shows it at a commit through the private interface `IVmmCompositionSwapChain`
//! {6f1e3a4c-2b0d-4c71-9a55-7d1e0c3b9a01} (the same one Wine's dxgi answers, lane patch
//! 0005): `SetCompositionTarget(target, src, dst)`, `src` in buffer pixels and `dst` in the
//! target's client pixels; a null target detaches it. Present then goes into the target's
//! frame like a window swap chain's (backend A of the design: direct flip, no compositor
//! pass). When the visible part is the whole buffer at the client origin the buffer itself
//! is presented (zero copy into the frame); a pooled swap chain larger than the control has
//! its visible box copied on the GPU into a texture of the visible size first; a visual
//! offset in the control (the executor presents at the client origin only) is drawn with GDI
//! at its place. A Present while detached (or with the target's window
//! minimised) is held and shown by the next attach: an app (such as Paint.NET) may present a
//! swap chain before attaching it to a visual's brush and committing.
//!
//! Lock order: the D3D12 queue order lock (`replay`), the device's multithread lock (a
//! recursive critical section), the swap chain's `comp` mutex, then the device's recorder
//! (`rec`). Synchronous Present and `show_held` take them in this order: a GDI present under
//! `comp` takes the multithread lock (`gdi_present_at`), and an app may call Present inside
//! ID3D10Multithread::Enter, so `comp` before it could deadlock against the compositor's
//! thread. Present paces before taking any of them; nothing that holds the recorder takes
//! `comp`. SetCompositionTarget may run inside Enter too (a Commit): it only stores the target
//! under `comp`, and for D3D12 the queue thread shows the held Present afterwards.
//! `comp_direct` locks `desc` briefly then `comp` briefly and drops both before
//! `present_queued`.

#![allow(
    non_snake_case,
    reason = "COM method names follow the interface (SetCompositionTarget)"
)]

use super::*;
use crate::compplace::{Marks, place};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetWindowThreadProcessId, IsIconic, IsWindow, PostMessageW,
};

/// vmmate's private interface on composition swap chains (see the module docs).
#[windows_core::interface("6f1e3a4c-2b0d-4c71-9a55-7d1e0c3b9a01")]
pub(crate) unsafe trait IVmmCompositionSwapChain: IUnknown {
    pub(crate) fn SetCompositionTarget(
        &self,
        target: HWND,
        src: *const RECT,
        dst: *const RECT,
    ) -> HRESULT;
}

/// A Present held while detached or minimised: its sync interval, flags, and for D3D12 the
/// buffer index that was presented (never a texture reference: ResizeBuffers counts references).
#[derive(Clone, Copy)]
struct Pending {
    sync: u32,
    flags: u32,
    buffer: Option<u32>,
}

/// Where a composition swap chain is shown, and its held Present.
#[derive(Default)]
pub(super) struct CompState {
    /// The target window (null: detached).
    target: HWND,
    src: RECT,
    dst: RECT,
    /// A Present not shown yet (detached or minimised target).
    pending: Option<Pending>,
    /// The visible-size texture of the last copied Present (reused while its size and
    /// format stay).
    shown: Option<(ID3D11Texture2D, (u32, u32, DXGI_FORMAT))>,
    /// Cached `winemagic_window_layer(target, 1) != 0` result on desktop display (true: one
    /// use of the window's layer, given back when the target changes).
    layer: Option<(HWND, bool)>,
    /// ResizeBuffers so far: a buffer fetched before one is not shown after it.
    resizes: u32,
    /// Window this swap chain currently counts as marked in win32u's direct-drawn area.
    marked: Option<HWND>,
}

// SAFETY: a queued Present carries it to the D3D12 queue thread. Window handles are plain
// values valid on any thread, and `shown` is a texture this DLL created (free-threaded, as
// for SendCom).
unsafe impl Send for CompState {}

/// Wine's internal message to mark (wParam -2) or unmark (-3) a window's client area as
/// drawn directly (lParam 1), so win32u's enlarged window copy leaves it out (engine patch
/// 0287, `DIRECT_AREA_MARK` and `DIRECT_AREA_UNMARK`, which also asserts the number).
const WM_WINE_SETPIXELFORMAT: u32 = 0x8000_000D;

/// `VMMATE_COMP_AREA=0`: stop posting direct-drawn client marks to win32u. Read once per process.
fn comp_area_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_COMP_AREA"))
}

/// Post a direct-drawn client mark (or unmark) to `hwnd` if this process still owns it.
fn post_mark(hwnd: HWND, direct: bool) {
    if !own_window(hwnd) {
        return;
    }
    let format: isize = if direct { -2 } else { -3 };
    let wp = WPARAM(format as usize);
    // SAFETY: PostMessageW takes any window handle; `own_window` checked it is ours.
    let _ = unsafe { PostMessageW(Some(hwnd), WM_WINE_SETPIXELFORMAT, wp, LPARAM(1)) };
}

/// Keep win32u's per-window direct-drawn mark in step with this swap chain's state.
fn mark(st: &mut CompState, want: Option<HWND>) {
    if !comp_area_on() || st.marked == want {
        return;
    }
    // Leaf lock: held across PostMessageW so posted messages keep the order of the counts.
    static MARKS: Mutex<Marks> = Mutex::new(Marks::new());
    let Ok(mut marks) = MARKS.lock() else {
        return;
    };
    if let Some(old) = st.marked.take()
        && marks.remove(old.0 as isize)
    {
        post_mark(old, false);
    }
    if let Some(new) = want {
        st.marked = Some(new);
        if marks.add(new.0 as isize) {
            post_mark(new, true);
        }
    }
}

/// Whether a `bw` x `bh` buffer at the state's placement covers its target's client area.
fn covers_client(st: &CompState, bw: u32, bh: u32) -> bool {
    let mut client = RECT::default();
    // SAFETY: valid out pointer; any handle is accepted.
    if unsafe { GetClientRect(st.target, &mut client) }.is_err() {
        return false;
    }
    let (cw, ch) = (client.right.max(0) as u32, client.bottom.max(0) as u32);
    place(bw, bh, cw, ch, rect(st.src), rect(st.dst)).is_some_and(|p| p.covers(cw, ch))
}

/// Gives back one use of a window's Metal layer.
fn layer_off(layer: Option<(HWND, bool)>) {
    if let Some((h, true)) = layer
        && let Some(f) = winemagic_window_layer()
    {
        // SAFETY: the export takes any window handle.
        unsafe { f(h, 0) };
    }
}

/// The swap chain goes away: its use of the target's Metal layer and direct-drawn mark end.
pub(super) fn release_layer(comp: &Mutex<CompState>) {
    let layer = comp.lock().ok().and_then(|mut st| {
        mark(&mut st, None);
        st.layer.take()
    });
    layer_off(layer);
}

/// ResizeBuffers: the held Present and the cached copy texture are of the old buffers.
pub(super) fn resized(comp: &Mutex<CompState>) {
    let shown = comp.lock().ok().and_then(|mut st| {
        st.resizes = st.resizes.wrapping_add(1);
        st.pending = None;
        st.shown.take()
    });
    drop(shown);
}

/// A queued direct Present runs: the locked state while the swap chain still shows in `hwnd`
/// (held until the Present is recorded). If the target changed, the Present is held instead: the
/// attach queued its own [`SwapChain_Impl::show_held`] behind it.
pub(super) fn shown_in(
    comp: &Mutex<CompState>,
    hwnd: u64,
    sync: u32,
    flags: u32,
    buffer: u32,
) -> Option<std::sync::MutexGuard<'_, CompState>> {
    let mut st = comp.lock().ok()?;
    if st.target.0 as u64 == hwnd {
        return Some(st);
    }
    st.pending = Some(Pending {
        sync,
        flags,
        buffer: Some(buffer),
    });
    None
}

/// `VMMATE_D3D12_COMPOSITION=0`: refuse CreateSwapChainForComposition on our D3D12 queues
/// with E_NOTIMPL, as before. Read once per process.
fn d3d12_composition_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D12_COMPOSITION"))
}

/// The target is a live window that is not minimised (a minimised window's frame is not
/// shown; the Present is held for the restore's next commit).
fn visible(target: HWND) -> bool {
    if target.is_invalid() {
        return false;
    }
    // SAFETY: plain user32 calls on a window handle (any value is accepted).
    unsafe {
        if !IsWindow(Some(target)).as_bool() {
            return false;
        }
        let root = GetAncestor(target, GA_ROOT);
        !IsIconic(if root.is_invalid() { target } else { root }).as_bool()
    }
}

impl Factory_Impl {
    pub(super) fn create_swap_chain_for_composition(
        &self,
        device: Ref<IUnknown>,
        desc: *const DXGI_SWAP_CHAIN_DESC1,
        _restrict: Ref<IDXGIOutput>,
    ) -> Result<IDXGISwapChain1> {
        if desc.is_null() || device.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked non-null.
        let d = unsafe { *desc };
        // Windows: composition swap chains are flip model with an explicit size.
        if !matches!(d.SwapEffect.0, 3 | 4) || d.Width == 0 || d.Height == 0 {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        let device = device.unwrap().clone();
        // Foreign D3D12 queues (Wine's d3d12 on vkd3d) stay E_NOTIMPL; ours are allowed
        // unless disabled by VMMATE_D3D12_COMPOSITION=0.
        if device
            .cast::<windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue>()
            .is_ok()
            && !(d3d12_composition_on() && d3d12::Chain::is_our_queue(&device))
        {
            return Err(E_NOTIMPL.into());
        }
        self.make_swap_chain_ex(device, HWND::default(), d, None, true)
    }
}

impl SwapChain_Impl {
    /// The device's multithread lock (held around `comp`: see the module docs).
    fn mt_lock(&self) -> Option<Arc<mt::MtLock>> {
        self.d3d_device()
            .ok()
            .and_then(|d| d.cast_object_ref::<Device>().ok().map(|d| d.mt.clone()))
    }

    /// Target window for a direct queued D3D12 composition Present (`present_dirty_inner`):
    /// only when attached to a live, visible window of this process covering the whole buffer
    /// at the origin, with a GPU executor (and a window layer on desktop display). Clears any
    /// held Present on success and releases `comp` before returning.
    pub(super) fn comp_direct(&self) -> Option<HWND> {
        self.d12.as_ref()?;
        let comp = self.comp.as_ref()?;
        let executor = self
            .d3d_device()
            .and_then(|d| device_gpu(&d))
            .is_ok_and(|(_, e)| e);
        if !executor {
            return None;
        }
        let (bw, bh) = self.desc.lock().ok().map(|d| (d.Width, d.Height))?;
        let mut st = comp.lock().ok()?;
        let target = st.target;
        if !visible(target) || !own_window(target) {
            return None;
        }
        if !crate::compplace::direct(bw, bh, rect(st.src), rect(st.dst)) {
            return None;
        }
        if desktop_display() {
            let ok = match st.layer {
                Some((h, ok)) if h == target => ok,
                _ => {
                    layer_off(st.layer.take());
                    let ok = winemagic_window_layer()
                        // SAFETY: the target window; the export only reads the handle.
                        .is_some_and(|f| unsafe { f(target, 1) } != 0);
                    st.layer = Some((target, ok));
                    ok
                }
            };
            if !ok {
                return None;
            }
        }
        let want = (!desktop_display() && covers_client(&st, bw, bh)).then_some(target);
        mark(&mut st, want);
        st.pending = None;
        Some(target)
    }

    /// Present of a composition swap chain (`present_dirty_inner` after pacing; `tex` is
    /// its back buffer).
    pub(super) fn comp_present(
        &self,
        comp: &Mutex<CompState>,
        tex: &ID3D11Texture2D,
        sync: u32,
        flags: u32,
        latency: u32,
    ) -> HRESULT {
        let mt = self.mt_lock();
        let _mt = mt.as_deref().map(mt::MtLock::hold);
        let Ok(mut st) = comp.lock() else {
            return S_OK;
        };
        if !visible(st.target) || !self.comp_show(&mut st, tex, sync, flags, latency) {
            st.pending = Some(Pending {
                sync,
                flags,
                buffer: self.d12.as_ref().map(d3d12::Chain::current),
            });
        } else {
            st.pending = None;
        }
        S_OK
    }

    /// Shows the held Present, if any, in the target attached now (the queue thread's job after
    /// an attach; the caller's own work for D3D11, or for D3D12 without a queue thread).
    fn show_held(&self) {
        let Some(comp) = &self.comp else { return };
        let mt = self.mt_lock();
        // the queue order lock comes before the multithread lock: a caller holding the latter
        // leaves the frame for the next Present or commit
        if self.d12.is_some() && mt.as_deref().is_some_and(mt::MtLock::owned) {
            return;
        }
        let latency = self.gpu_latency();
        // An app presenting on another thread meanwhile makes the fetched buffer stale; after
        // the last try the Present stays held for the next commit.
        for _ in 0..8 {
            // the held buffer's texture, before the locks (replay, mt, comp, recorder)
            let Some((resizes, held)) = comp
                .lock()
                .ok()
                .and_then(|st| st.pending.map(|p| (st.resizes, p.buffer)))
            else {
                return;
            };
            let tex = match (&self.d12, held) {
                (Some(c), Some(i)) => c.texture(i, || self.new_back_texture()),
                _ => self.back_buffer(),
            };
            let Ok(tex) = tex.map(refs::Ours::new) else {
                return;
            };
            let _order = self.d12.as_ref().map(d3d12::Chain::order);
            // removed: no Present reaches the executor any more
            if self.d12.as_ref().is_some_and(|c| c.core().is_removed()) {
                return;
            }
            let _mt = mt.as_deref().map(mt::MtLock::hold);
            let Ok(mut st) = comp.lock() else { return };
            let Some(p) = st.pending else { return };
            if p.buffer != held || st.resizes != resizes {
                continue;
            }
            if visible(st.target) && self.comp_show(&mut st, &tex, p.sync.min(1), p.flags, latency)
            {
                st.pending = None;
            }
            return;
        }
    }

    /// Tests: whether a Present is held.
    #[cfg(test)]
    pub(crate) fn test_held(&self) -> bool {
        self.comp
            .as_ref()
            .is_some_and(|c| c.lock().is_ok_and(|st| st.pending.is_some()))
    }

    /// Tests: the window this swap chain counts as marked.
    #[cfg(test)]
    pub(crate) fn test_marked(&self) -> Option<HWND> {
        self.comp
            .as_ref()
            .and_then(|c| c.lock().ok().and_then(|st| st.marked))
    }

    /// Shows `tex` in the attached target (under `comp`). False: nothing was shown (empty
    /// rectangles, no executor), the Present stays held.
    fn comp_show(
        &self,
        st: &mut CompState,
        tex: &ID3D11Texture2D,
        sync: u32,
        flags: u32,
        latency: u32,
    ) -> bool {
        let Ok(t) = tex.cast_object_ref::<Texture2D>() else {
            return false;
        };
        let executor = self
            .d3d_device()
            .and_then(|d| device_gpu(&d))
            .is_ok_and(|(_, e)| e);
        // The target was a window of this process when attached; a handle destroyed and
        // reused since then (by another process's window) gets no frames.
        if !own_window(st.target) {
            mark(st, None);
            return false;
        }
        let mut client = RECT::default();
        // SAFETY: valid out pointer; any handle is accepted.
        if unsafe { GetClientRect(st.target, &mut client) }.is_err() {
            return false;
        }
        let (bw, bh) = (t.desc.Width, t.desc.Height);
        let (cw, ch) = (client.right.max(0) as u32, client.bottom.max(0) as u32);
        let Some(p) = place(bw, bh, cw, ch, rect(st.src), rect(st.dst)) else {
            mark(st, None);
            return false;
        };
        // A visible desktop (winemac): drawn into the target with GDI, as window swap
        // chains without a layer are.
        if desktop_display() {
            // a layer left from direct Presents would cover what GDI draws
            layer_off(st.layer.take());
            mark(st, None);
            return self.gdi_present_at(tex, t.desc, st.target, Some(p));
        }
        if !executor {
            mark(st, None);
            log_once("composition swap chain without the GPU executor: not shown");
            return false;
        }
        // A visual offset in the control: the executor presents at the client origin only,
        // so such a Present is drawn with GDI at its place (read back, a frame of latency)
        // rather than covering the window's pixels above and left of it. Visuals at (0, 0) of
        // their control never take this path.
        if p.dx != 0 || p.dy != 0 {
            mark(st, None);
            return self.gdi_present_at(tex, t.desc, st.target, Some(p));
        }
        let target = st.target.0 as u64;
        let want = p.covers(cw, ch).then_some(st.target);
        if p.whole(bw, bh) {
            mark(st, want);
            rec(&t.gpu, |r| {
                r.set_frames_in_flight(latency);
                r.present_region(t.id, target, sync, flags, None);
                super::vsync::note(r);
            });
            return true;
        }
        // The visible box (a pooled swap chain larger than the control), copied into a
        // texture of the visible size.
        let key = (p.w, p.h, t.desc.Format);
        if st.shown.as_ref().is_none_or(|(_, k)| *k != key) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: key.0,
                Height: key.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: t.desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let Ok(dev) = self.d3d_device() else {
                return false;
            };
            let Ok(s) = new_texture(dev, &t.gpu, desc, std::ptr::null()) else {
                return false;
            };
            st.shown = Some((s, key));
        }
        let Some((s, _)) = &st.shown else {
            return false;
        };
        let Ok(so) = s.cast_object_ref::<Texture2D>() else {
            return false;
        };
        let so_id = so.id;
        mark(st, want);
        let src_box = gc::Box3 {
            left: p.sx,
            top: p.sy,
            front: 0,
            right: p.sx + p.w,
            bottom: p.sy + p.h,
            back: 1,
        };
        rec(&t.gpu, |r| {
            r.copy_subresource_region(so_id, 0, [0, 0, 0], t.id, 0, Some(src_box));
            r.set_frames_in_flight(latency);
            r.present_region(so_id, target, sync, flags, None);
            super::vsync::note(r);
        });
        true
    }
}

/// `hwnd` is a live window of this process.
fn own_window(hwnd: HWND) -> bool {
    let mut pid = 0u32;
    // SAFETY: valid out pointer; any handle is accepted.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) != 0 && pid == GetCurrentProcessId() }
}

fn rect(r: RECT) -> (i32, i32, i32, i32) {
    (r.left, r.top, r.right, r.bottom)
}

fn log_once(msg: &str) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        log_line(msg);
    }
}

impl IVmmCompositionSwapChain_Impl for SwapChain_Impl {
    unsafe fn SetCompositionTarget(
        &self,
        target: HWND,
        src: *const RECT,
        dst: *const RECT,
    ) -> HRESULT {
        let Some(comp) = &self.comp else {
            return DXGI_ERROR_INVALID_CALL;
        };
        let attach = !target.is_invalid();
        if attach {
            if src.is_null() || dst.is_null() {
                return E_INVALIDARG;
            }
            // only a window of this process (the compositor's targets are)
            if !own_window(target) {
                return E_INVALIDARG;
            }
        }
        // The caller may hold the device's multithread lock (ID3D11Multithread::Enter), which the
        // queue thread needs for the lists queued so far: nothing here waits for that thread or
        // for the queue order lock. `comp` is only held by threads that need neither.
        // `desc` is released before `comp` is taken, as in `comp_direct`.
        let size = self.desc.lock().ok().map(|d| (d.Width, d.Height));
        let layer = {
            let Ok(mut st) = comp.lock() else {
                return E_FAIL;
            };
            let layer = if st.target == target {
                None
            } else {
                st.layer.take()
            };
            st.target = target;
            if attach {
                // SAFETY: both checked non-null; the caller's rectangles.
                (st.src, st.dst) = unsafe { (*src, *dst) };
            }
            // Marked here already when a held Present is about to show (a D3D12 one later, on
            // the queue thread): the swap chain it replaces is detached next, and the window
            // must not lose its mark in between. A picture that only moved keeps its mark while
            // it still covers the window.
            let shows = attach
                && !desktop_display()
                && ((st.pending.is_some() && visible(target)) || st.marked == Some(target))
                && size.is_some_and(|(w, h)| covers_client(&st, w, h));
            mark(&mut st, shows.then_some(target));
            layer
        };
        layer_off(layer);
        if !attach {
            return S_OK;
        }
        match &self.d12 {
            // in queue order: also shows a direct Present queued before this for the old target
            Some(c) if c.queue_thread().is_some() => {
                let me: IDXGISwapChain1 = self.to_interface::<IDXGISwapChain4>().into();
                let me = SendCom(me);
                c.core().queue_op(
                    c.queue_id(),
                    Box::new(move || {
                        let me = me;
                        if let Ok(sc) = me.0.cast_object_ref::<SwapChain>() {
                            sc.show_held();
                        }
                    }),
                    None,
                    false,
                );
            }
            _ => self.show_held(),
        }
        S_OK
    }
}
