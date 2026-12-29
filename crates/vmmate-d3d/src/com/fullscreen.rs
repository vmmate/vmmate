//! DXGI's fullscreen state and target resizing on VMMate's one virtual display.
//!
//! Fullscreen is the window made to cover its output: top-level windows get `WS_POPUP` with
//! caption, system menu, min/max boxes and sizing frame removed from the style (child windows
//! clear the same frame bits and `WS_POPUP`), edge bits (`WS_EX_DLGMODALFRAME`,
//! `WS_EX_WINDOWEDGE`, `WS_EX_CLIENTEDGE`, `WS_EX_STATICEDGE`) removed from the exstyle, and
//! top-level windows placed `HWND_TOPMOST` via `SetWindowPos`; other bits stay. Its rect becomes
//! the output's desktop rect. Going windowed, or releasing the swap chain, restores the saved
//! styles, z-order class and rect. With
//! DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH the display mode follows, as in Windows' DXGI: fullscreen
//! switches to the mode closest to the buffers' size, ResizeTarget in fullscreen to the given mode,
//! windowed (or the swap chain released) back to the registry mode (`sysmodes`; virtual with
//! winemagic, never on a visible desktop). Without the flag the mode stays. ResizeTarget resizes a
//! windowed swap chain's window so that its client area has the mode's size.

use super::*;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, GWL_EXSTYLE, GWL_STYLE, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IsWindow,
    SET_WINDOW_POS_FLAGS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER,
    SetWindowLongW, SetWindowPos, WINDOW_EX_STYLE, WINDOW_STYLE,
};

/// The fullscreen state of a swap chain.
#[derive(Default)]
pub struct Fullscreen {
    pub on: bool,
    pub target: Option<IDXGIOutput>,
    /// The window's style, exstyle and rect before it went fullscreen.
    saved: Option<(i32, i32, RECT)>,
    /// The display mode was switched for this fullscreen state (restored on leaving it).
    mode_set: bool,
}

/// DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.
const ALLOW_MODE_SWITCH: u32 = 2;

/// SetFullscreenState calls of other threads while one is changing the window: the
/// latest request (its ticket, fullscreen, target), applied by that call before it returns.
pub type Queued = Option<(u64, bool, Option<IDXGIOutput>)>;

/// How long a queued SetFullscreenState waits for the owner's result.
const QUEUED_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

const WS_CHILD: i32 = 0x4000_0000;
const POPUP: i32 = i32::MIN;
const CAPTION_AND_CONTROLS: i32 = 0x00c0_0000 | 0x0008_0000 | 0x0003_0000;
const SIZING_FRAME: i32 = 0x0004_0000;
const EDGES: i32 = 0x0001 | 0x0100 | 0x0200 | 0x0002_0000;
const WS_EX_TOPMOST: i32 = 0x0000_0008;

pub(super) fn fullscreen_style(style: i32) -> i32 {
    let stripped = style & !(CAPTION_AND_CONTROLS | SIZING_FRAME);
    if style & WS_CHILD != 0 {
        stripped & !POPUP
    } else {
        stripped | POPUP
    }
}

pub(super) fn fullscreen_exstyle(exstyle: i32) -> i32 {
    exstyle & !EDGES
}

fn set_pos(hwnd: HWND, after: HWND, r: RECT, flags: SET_WINDOW_POS_FLAGS) {
    // SAFETY: plain call on the app's window.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            Some(after),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            flags | SWP_NOACTIVATE,
        )
    };
}

/// The swap chain host [`FsCore`] acts against (either the COM [`SwapChain`] or the native
/// i386 fullscreen companion in `fs_w64`).
pub(super) trait FsHost {
    /// Current buffer `(width, height, format, flags)`.
    fn desc(&self) -> Option<(u32, u32, DXGI_FORMAT, u32)>;
    /// Containing output when `SetFullscreenState(TRUE, NULL)` is called.
    fn containing_output(&self) -> Result<IDXGIOutput>;
    /// Called right after every successful `sysmodes::set` or `sysmodes::restore`, before any
    /// output rectangle is read.
    fn mode_changed(&self) {}
    /// Owned callback run on a helper thread right after a deferred mode restore succeeds (holds
    /// no reference to the swap chain or host).
    fn deferred_mode_changed(&self) -> Option<Box<dyn FnOnce() + Send>> {
        None
    }
    /// Called once per real fullscreen state change, outside every mutex.
    fn state_changed(&self, _on: bool, _target: Option<&IDXGIOutput>) {}
}

/// Shared fullscreen state and transitions for both the COM `SwapChain` and the native i386
/// fullscreen companion (`fs_w64`).
pub(super) struct FsCore {
    hwnd: HWND,
    fullscreen: Mutex<Fullscreen>,
    /// The thread whose SetFullscreenState is changing the window (0: none).
    fs_owner: AtomicU32,
    /// Other threads' SetFullscreenState meanwhile (the owner applies the latest).
    fs_queued: Mutex<Queued>,
    /// Tickets of queued SetFullscreenState calls, and the last one applied with its result.
    fs_ticket: AtomicU64,
    fs_last: Mutex<(u64, HRESULT)>,
}

// SAFETY: HWND is a Win32 handle valid from any thread, IDXGIOutput is a free-threaded COM
// interface, and all mutable state is synchronized by Mutex or atomics.
unsafe impl Send for FsCore {}
// SAFETY: as above.
unsafe impl Sync for FsCore {}

impl FsCore {
    pub(super) fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            fullscreen: Mutex::new(Fullscreen::default()),
            fs_owner: AtomicU32::new(0),
            fs_queued: Mutex::new(None),
            fs_ticket: AtomicU64::new(0),
            fs_last: Mutex::new((0, S_OK)),
        }
    }

    /// Back to the window the app had before fullscreen (going windowed, or the swap
    /// chain released while fullscreen): saved styles, z-order class and rect.
    pub(super) fn restore_window(&self, host: &impl FsHost) {
        let (was_on, mut saved, mode_set, _old_target) = self
            .fullscreen
            .lock()
            .map(|mut f| {
                // under the fullscreen lock, so the output's count follows `on` in order
                let was_on = std::mem::take(&mut f.on);
                if was_on {
                    super::gamma::fullscreen_changed(false);
                }
                (
                    was_on,
                    f.saved.take(),
                    std::mem::take(&mut f.mode_set),
                    f.target.take(),
                )
            })
            .unwrap_or((false, None, false, None));
        if was_on {
            host.state_changed(false, None);
        }
        let hwnd = self.hwnd.0 as usize;
        // SAFETY: plain calls.
        let foreign = unsafe { GetWindowThreadProcessId(self.hwnd, None) != GetCurrentThreadId() };
        // The mode goes back first. ChangeDisplaySettings broadcasts WM_DISPLAYCHANGE (2 s
        // per blocked window), so from another thread it runs on the helper below.
        if mode_set && !foreign && sysmodes::restore() {
            host.mode_changed();
        }
        let restore_mode_only = || {
            if mode_set
                && foreign
                && !spawn_pinned(
                    "vmmate-fs-mode-restore",
                    sysmodes::deferred_restore_then(host.deferred_mode_changed()),
                )
                && sysmodes::restore()
            {
                host.mode_changed();
            }
        };
        // A dead window has no styles or rect to restore, and counts as foreign because
        // GetWindowThreadProcessId returns 0: drop any pending entry and fall into the
        // mode-only path so the display mode is still restored.
        // SAFETY: plain call.
        let dead = !unsafe { IsWindow(Some(self.hwnd)) }.as_bool();
        if dead {
            take_pending(hwnd, !foreign);
            saved = None;
        }
        let Some(saved) = saved else {
            restore_mode_only();
            return;
        };
        if !foreign {
            // this restore supersedes one still pending from another thread
            take_pending(hwnd, true);
            restore(self.hwnd, saved);
            return;
        }
        // The window can still be destroyed by its own thread between the check above and here.
        // SAFETY: plain call.
        if !unsafe { IsWindow(Some(self.hwnd)) }.as_bool() {
            take_pending(hwnd, false);
            restore_mode_only();
            return;
        }
        // From another thread than the window's (a swap chain released or switched
        // elsewhere): the window calls send that thread messages and wait until it handles
        // them, which may be never if it waits for this one. They run on a helper thread
        // (pinned: it keeps the DLL loaded; it holds only the window handle and the saved
        // values), waited for a bounded time. The restore stays pending (`PENDING`) until
        // done: a fullscreen transition of the window meanwhile takes it over (cancelling
        // it, and using its saved values rather than the window's fullscreen ones).
        let generation = RESTORE_GEN.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut p) = PENDING.lock() {
            p.get_or_insert_with(Default::default).insert(
                hwnd,
                Pending {
                    generation,
                    saved,
                    in_call: false,
                },
            );
        }
        let done = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let signal = done.clone();
        let mode_restore =
            mode_set.then(|| sysmodes::deferred_restore_then(host.deferred_mode_changed()));
        let started = spawn_pinned(
            "vmmate-fs-restore",
            Box::new(move || {
                if let Some(r) = mode_restore {
                    r();
                }
                restore_pending(hwnd, generation);
                if let Ok(mut d) = signal.0.lock() {
                    *d = true;
                }
                signal.1.notify_all();
            }),
        );
        if !started {
            if mode_set && sysmodes::restore() {
                host.mode_changed();
            }
            // only this restore's entry (a newer one may have replaced it)
            if let Ok(mut p) = PENDING.lock()
                && let Some(m) = p.as_mut()
                && m.get(&hwnd).is_some_and(|e| e.generation == generation)
            {
                m.remove(&hwnd);
            }
            return;
        }
        let finished = done.0.lock().ok().is_some_and(|d| {
            done.1
                .wait_timeout_while(d, RESTORE_WAIT, |d| !*d)
                .is_ok_and(|(d, _)| *d)
        });
        if !finished {
            log_line(
                "fullscreen swap chain left fullscreen on another thread: its window is restored when its thread answers",
            );
        }
    }
}

/// How long a restore from another thread waits for the window's thread.
const RESTORE_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// A restore in flight on a helper thread.
#[derive(Clone, Copy)]
struct Pending {
    generation: u64,
    saved: Saved,
    /// The helper is inside a window call (sent to the window's thread, it lands when that
    /// thread handles its sent messages).
    in_call: bool,
}

/// Restores in flight on helper threads, by window.
static PENDING: Mutex<Option<crate::fasthash::FastMap<usize, Pending>>> = Mutex::new(None);
static RESTORE_GEN: AtomicU64 = AtomicU64::new(0);

type Saved = (i32, i32, RECT);

/// How long a take-over lets a helper's window call in flight land.
const IN_CALL_WAIT: std::time::Duration = std::time::Duration::from_millis(1000);

/// Takes over the pending restore of `hwnd`: the helper stops before its next window call.
/// A helper call already in flight could otherwise land after the caller's own window
/// changes (windowed styles over fullscreen ones), so the take-over first waits, bounded,
/// until that call is done. On the window's own thread (`own`) the call needs this thread
/// to handle its sent messages, so it does that while waiting (woken by a sent message, or
/// every few milliseconds to recheck); another thread just waits. Past the bound it takes
/// over anyway (logged).
fn take_pending(hwnd: usize, own: bool) -> Option<Saved> {
    use windows::Win32::UI::WindowsAndMessaging::{
        MSG, MSG_WAIT_FOR_MULTIPLE_OBJECTS_EX_FLAGS, MsgWaitForMultipleObjectsEx, PM_NOREMOVE,
        PM_QS_SENDMESSAGE, PeekMessageW, QS_SENDMESSAGE,
    };
    let until = std::time::Instant::now() + IN_CALL_WAIT;
    loop {
        if own {
            let mut msg = MSG::default();
            // SAFETY: handles this thread's sent messages (none removed from its queue).
            let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE) };
        }
        let now = std::time::Instant::now();
        {
            let mut p = PENDING.lock().ok()?;
            let m = p.as_mut()?;
            let e = *m.get(&hwnd)?;
            if !e.in_call || now >= until {
                if e.in_call {
                    log_line(
                        "fullscreen take-over: a restore's window call still in flight after 1 s, taken over anyway",
                    );
                }
                m.remove(&hwnd);
                return Some(e.saved);
            }
        }
        // the helper clears `in_call` without messaging this thread: recheck every few ms
        let ms = (until - now).as_millis().clamp(1, 5) as u32;
        if own {
            // SAFETY: no handles; wakes for a sent message or after `ms`.
            let _ = unsafe {
                MsgWaitForMultipleObjectsEx(
                    None,
                    ms,
                    QS_SENDMESSAGE,
                    MSG_WAIT_FOR_MULTIPLE_OBJECTS_EX_FLAGS(0),
                )
            };
        } else {
            std::thread::sleep(std::time::Duration::from_millis(u64::from(ms)));
        }
    }
}

/// Enters the next window call of the restore `generation` of `hwnd` if it is still the
/// pending one (`in_call` set under the same lock); its saved values.
fn enter_call(hwnd: usize, generation: u64) -> Option<Saved> {
    let mut p = PENDING.lock().ok()?;
    let e = p.as_mut()?.get_mut(&hwnd)?;
    if e.generation != generation {
        return None;
    }
    e.in_call = true;
    Some(e.saved)
}

/// Leaves a window call of the restore `generation` of `hwnd` (`last`: the restore is
/// done, its entry goes).
fn leave_call(hwnd: usize, generation: u64, last: bool) {
    if let Ok(mut p) = PENDING.lock()
        && let Some(m) = p.as_mut()
        && let Some(e) = m.get_mut(&hwnd)
        && e.generation == generation
    {
        if last {
            m.remove(&hwnd);
        } else {
            e.in_call = false;
        }
    }
}

/// The helper thread's restore: each window call only while it is still the pending one.
fn restore_pending(hwnd: usize, generation: u64) {
    let h = HWND(hwnd as *mut c_void);
    let Some((style, exstyle, rect)) = enter_call(hwnd, generation) else {
        return;
    };
    // SAFETY: plain call on the app's window.
    unsafe { SetWindowLongW(h, GWL_STYLE, style) };
    leave_call(hwnd, generation, false);
    if enter_call(hwnd, generation).is_none() {
        return;
    }
    // SAFETY: plain call on the app's window.
    unsafe { SetWindowLongW(h, GWL_EXSTYLE, exstyle) };
    leave_call(hwnd, generation, false);
    if enter_call(hwnd, generation).is_none() {
        return;
    }
    set_pos(h, z_after(style, exstyle), rect, SWP_FRAMECHANGED);
    leave_call(hwnd, generation, true);
}

/// Where a restored window goes in the z-order: children stay in their parent's order.
fn z_after(style: i32, exstyle: i32) -> HWND {
    if style & WS_CHILD != 0 {
        HWND_TOP
    } else if exstyle & WS_EX_TOPMOST != 0 {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    }
}

/// The window as the app had it before fullscreen: saved styles, z-order class and rect.
fn restore(hwnd: HWND, (style, exstyle, rect): Saved) {
    // SAFETY: plain calls on the app's window.
    unsafe {
        SetWindowLongW(hwnd, GWL_STYLE, style);
        SetWindowLongW(hwnd, GWL_EXSTYLE, exstyle);
    }
    set_pos(hwnd, z_after(style, exstyle), rect, SWP_FRAMECHANGED);
}

impl FsCore {
    /// The desktop rect of `output`.
    fn output_rect(output: &IDXGIOutput) -> Result<RECT> {
        // SAFETY: plain COM call.
        Ok(unsafe { output.GetDesc() }?.DesktopCoordinates)
    }

    /// Windowed <-> fullscreen (the containing output when none is given); leaving
    /// fullscreen with a target is DXGI_ERROR_INVALID_CALL, as in DXGI.
    ///
    /// The window calls run without the state's lock (a window of another thread answers
    /// them from its window procedure, which may call back in), with one thread changing
    /// the window at a time (`fs_owner`). A call nested in the owner's own window changes
    /// (from its window procedure, e.g. an Alt-Enter handler) leaves the state to the
    /// outer one. A call from another thread meanwhile is queued (a ticket); the owner
    /// applies the latest queued request before it returns and records its result. The
    /// queued caller waits for that result a short, bounded time (`QUEUED_WAIT`), never
    /// longer: the owner's window calls may be waiting for this very thread's messages.
    /// When the wait ends first it returns S_OK and the change still happens. A request
    /// superseded by a later one before it was applied reports S_OK.
    pub(super) fn set_fullscreen_state(
        &self,
        host: &impl FsHost,
        full: BOOL,
        target: Option<IDXGIOutput>,
    ) -> Result<()> {
        if !full.as_bool() && target.is_some() {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        // SAFETY: plain call.
        let me = unsafe { GetCurrentThreadId() };
        let mut req = Some((full.as_bool(), target));
        let mut result = Ok(());
        let mut ticket = 0;
        loop {
            match self
                .fs_owner
                .compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => {
                    // released however this ends (a panic in a window call included)
                    struct Owner<'a>(&'a AtomicU32);
                    impl Drop for Owner<'_> {
                        fn drop(&mut self) {
                            self.0.store(0, Ordering::SeqCst);
                        }
                    }
                    let owner = Owner(&self.fs_owner);
                    if let Some((f, t)) = req.take() {
                        result = self.change_fullscreen(host, f, t);
                    }
                    while let Some((n, f, t)) =
                        self.fs_queued.lock().ok().and_then(|mut q| q.take())
                    {
                        let r = self.change_fullscreen(host, f, t);
                        if let Ok(mut last) = self.fs_last.lock() {
                            *last = (n, r.as_ref().err().map_or(S_OK, |e| e.code()));
                        }
                    }
                    drop(owner);
                    // a request queued between the last look and the release: apply it
                    if self.fs_queued.lock().is_ok_and(|q| q.is_none()) {
                        break;
                    }
                }
                Err(owner) if owner == me => return Ok(()),
                Err(_) => {
                    let replaced = if let Some((f, t)) = req.take()
                        && let Ok(mut q) = self.fs_queued.lock()
                    {
                        // the ticket under the queue's lock: a later request always
                        // replaces an earlier one, never the other way round
                        ticket = self.fs_ticket.fetch_add(1, Ordering::SeqCst) + 1;
                        q.replace((ticket, f, t))
                    } else {
                        None
                    };
                    drop(replaced);
                    // the owner may have finished before it could see the request
                    if self.fs_owner.load(Ordering::SeqCst) != 0 {
                        break;
                    }
                }
            }
        }
        if ticket == 0 {
            return result;
        }
        // queued: the owner's result for this request, if it comes in time
        let until = std::time::Instant::now() + QUEUED_WAIT;
        while std::time::Instant::now() < until {
            let last = self.fs_last.lock().map(|l| *l).unwrap_or((0, S_OK));
            if last.0 >= ticket {
                return if last.0 == ticket {
                    last.1.ok()
                } else {
                    Ok(())
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        Ok(())
    }

    fn change_fullscreen(
        &self,
        host: &impl FsHost,
        full: bool,
        target: Option<IDXGIOutput>,
    ) -> Result<()> {
        if !full {
            self.restore_window(host);
            return Ok(());
        }
        let target = match target {
            Some(o) => o,
            None => host.containing_output()?,
        };
        if let Some((w, h, format, flags)) = host.desc()
            && flags & ALLOW_MODE_SWITCH != 0
        {
            let ok = self.switch_mode(host, w, h, 0, format);
            if let Ok(mut f) = self.fullscreen.lock() {
                f.mode_set |= ok;
            }
        }
        let rect = match Self::output_rect(&target) {
            Ok(r) => r,
            Err(e) => {
                // no fullscreen after all: the mode switched for it goes back
                if self.fullscreen.lock().is_ok_and(|f| f.mode_set && !f.on) {
                    if let Ok(mut f) = self.fullscreen.lock() {
                        f.mode_set = false;
                    }
                    if sysmodes::restore() {
                        host.mode_changed();
                    }
                }
                return Err(e);
            }
        };
        let need_save = self
            .fullscreen
            .lock()
            .map_err(|_| Error::from(E_FAIL))?
            .saved
            .is_none();
        let mut style = 0;
        if need_save {
            // a restore still pending from another thread holds the window's own values (the
            // window still shows the fullscreen ones): take it over
            // SAFETY: plain calls.
            let own = unsafe { GetWindowThreadProcessId(self.hwnd, None) == GetCurrentThreadId() };
            let saved = take_pending(self.hwnd.0 as usize, own).unwrap_or_else(|| {
                let mut wr = RECT::default();
                // SAFETY: plain calls on the app's window.
                unsafe {
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                    (
                        GetWindowLongW(self.hwnd, GWL_STYLE),
                        GetWindowLongW(self.hwnd, GWL_EXSTYLE),
                        wr,
                    )
                }
            });
            style = saved.0;
            if let Ok(mut f) = self.fullscreen.lock() {
                f.saved = Some(saved);
            }
            // SAFETY: plain calls on the app's window.
            unsafe {
                SetWindowLongW(self.hwnd, GWL_STYLE, fullscreen_style(saved.0));
                SetWindowLongW(self.hwnd, GWL_EXSTYLE, fullscreen_exstyle(saved.1));
            }
        } else if let Ok(f) = self.fullscreen.lock()
            && let Some(s) = f.saved
        {
            style = s.0;
        }
        let (changed, prev_target) = if let Ok(mut f) = self.fullscreen.lock() {
            let prev_on = std::mem::replace(&mut f.on, true);
            let prev_raw = f.target.as_ref().map(|o| o.as_raw());
            let new_raw = target.as_raw();
            let prev = f.target.replace(target.clone());
            // under the fullscreen lock, so the output's count follows `on` in order
            if !prev_on {
                super::gamma::fullscreen_changed(true);
            }
            (!prev_on || prev_raw != Some(new_raw), prev)
        } else {
            (false, None)
        };
        drop(prev_target);
        if changed {
            host.state_changed(true, Some(&target));
        }
        // child windows stay in their parent's z-order
        let after = if style & WS_CHILD != 0 {
            HWND_TOP
        } else {
            HWND_TOPMOST
        };
        set_pos(self.hwnd, after, rect, SWP_FRAMECHANGED);
        Ok(())
    }

    pub(super) fn get_fullscreen_state(
        &self,
        full: *mut BOOL,
        target: OutRef<IDXGIOutput>,
    ) -> Result<()> {
        let (on, t) = self
            .fullscreen
            .lock()
            .map(|f| (f.on, f.target.clone()))
            .unwrap_or((false, None));
        if !full.is_null() {
            // SAFETY: out pointer.
            unsafe { *full = on.into() };
        }
        let _ = target.write(t);
        Ok(())
    }

    /// Whether the swap chain was created with DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.
    fn mode_switch(&self, host: &impl FsHost) -> bool {
        host.desc()
            .is_some_and(|(_, _, _, flags)| flags & ALLOW_MODE_SWITCH != 0)
    }

    /// Switches the display to the mode closest to `width` x `height` (0 x 0: the current
    /// size) at `hz` (0: any) in the depth of `format`. True when the display has it.
    fn switch_mode(
        &self,
        host: &impl FsHost,
        width: u32,
        height: u32,
        hz: u32,
        format: DXGI_FORMAT,
    ) -> bool {
        let all = sysmodes::all();
        let mut list = crate::modes::of_depth(&all, crate::modes::dxgi_depth(format.0 as u32));
        if list.is_empty() {
            list = crate::modes::of_depth(&all, 32);
        }
        let ok = crate::modes::closest(&list, width, height, hz, sysmodes::current())
            .is_some_and(sysmodes::set);
        if ok {
            host.mode_changed();
        }
        ok
    }

    /// Whether the swap chain is fullscreen (GetDesc's Windowed).
    pub(super) fn is_fullscreen(&self) -> bool {
        self.fullscreen.lock().is_ok_and(|f| f.on)
    }

    /// ResizeTarget: windowed, the window gets a client area of the mode's size (menu
    /// bar not counted, as DXGI); fullscreen, the window keeps covering its output (one mode).
    pub(super) fn resize_target(
        &self,
        host: &impl FsHost,
        mode: *const DXGI_MODE_DESC,
    ) -> Result<()> {
        // SAFETY: the app passes a mode or null.
        let Some(mode) = (unsafe { mode.as_ref() }) else {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        };
        if self.is_fullscreen() {
            if self.mode_switch(host) {
                let hz = match mode.RefreshRate {
                    r if r.Numerator != 0 && r.Denominator != 0 => r.Numerator / r.Denominator,
                    _ => 0,
                };
                let ok = self.switch_mode(host, mode.Width, mode.Height, hz, mode.Format);
                if let Ok(mut f) = self.fullscreen.lock() {
                    f.mode_set |= ok;
                }
            }
            let target = self.fullscreen.lock().ok().and_then(|f| f.target.clone());
            if let Some(t) = target {
                set_pos(self.hwnd, HWND_TOP, Self::output_rect(&t)?, SWP_NOZORDER);
            }
            return Ok(());
        }
        let (w, h) = (mode.Width as i32, mode.Height as i32);
        let mut r = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        // SAFETY: plain calls on the app's window.
        unsafe {
            let style = WINDOW_STYLE(GetWindowLongW(self.hwnd, GWL_STYLE) as u32);
            let exstyle = WINDOW_EX_STYLE(GetWindowLongW(self.hwnd, GWL_EXSTYLE) as u32);
            // DXGI sizes the window without its menu bar (the client area loses it)
            let _ = AdjustWindowRectEx(&mut r, style, false, exstyle);
        }
        set_pos(self.hwnd, HWND_TOP, r, SWP_NOMOVE | SWP_NOZORDER);
        Ok(())
    }
}

impl FsHost for SwapChain {
    fn desc(&self) -> Option<(u32, u32, DXGI_FORMAT, u32)> {
        self.desc
            .lock()
            .ok()
            .map(|d| (d.Width, d.Height, d.Format, d.Flags))
    }

    fn containing_output(&self) -> Result<IDXGIOutput> {
        let dxgi: IDXGIDevice = self.device.cast()?;
        // SAFETY: plain COM calls.
        unsafe { dxgi.GetAdapter()?.EnumOutputs(0) }
    }

    #[cfg(target_arch = "x86")]
    fn mode_changed(&self) {
        if crate::wow64face::rt::native_live() {
            super::fs_w64::send_display_block();
        }
    }

    #[cfg(target_arch = "x86")]
    fn deferred_mode_changed(&self) -> Option<Box<dyn FnOnce() + Send>> {
        crate::wow64face::rt::native_live()
            .then(|| Box::new(super::fs_w64::send_display_block) as Box<dyn FnOnce() + Send>)
    }
}

impl SwapChain {
    pub(super) fn restore_window(&self) {
        self.fs.restore_window(self);
    }

    pub(super) fn is_fullscreen(&self) -> bool {
        self.fs.is_fullscreen()
    }
}

impl SwapChain_Impl {
    pub(super) fn set_fullscreen_state(&self, full: BOOL, t: Ref<IDXGIOutput>) -> Result<()> {
        self.fs
            .set_fullscreen_state(&**self, full, t.as_ref().cloned())
    }

    pub(super) fn get_fullscreen_state(
        &self,
        full: *mut BOOL,
        target: OutRef<IDXGIOutput>,
    ) -> Result<()> {
        self.fs.get_fullscreen_state(full, target)
    }

    pub(super) fn resize_target(&self, mode: *const DXGI_MODE_DESC) -> Result<()> {
        self.fs.resize_target(&**self, mode)
    }
}
