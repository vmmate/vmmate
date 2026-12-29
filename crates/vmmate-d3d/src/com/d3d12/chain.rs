//! Swap chains on D3D12 queues: ours (rotating flip-model buffers presented through the
//! queue's D3D11 device, ordered with the queue's work) and other implementations' (Wine's
//! d3d12 on vkd3d), which go to Wine's own DXGI.

use super::*;

/// The D3D12 side of a swap chain created on one of our command queues: its flip-model
/// buffers (D3D11 textures of the queue's device, each also an ID3D12Resource) and which one
/// is current.
pub(crate) struct Chain {
    core: Arc<Core>,
    device: ID3D12Device,
    pub(crate) queue: ID3D12CommandQueue,
    qid: u32,
    bufs: Mutex<Vec<Option<(ID3D11Texture2D, ID3D12Resource)>>>,
    cur: AtomicU32,
    count: AtomicU32,
    /// BET-STALL S9/S10 (`VMMATE_D3D12_APP_LATENCY=1`): this chain's Presents between the app's
    /// thread and the queue thread.
    pub(crate) latency: Arc<crate::app_latency::Gate<crate::recorder::FenceTicket>>,
}

// SAFETY: as `Core` (our own free-threaded objects, behind locks).
unsafe impl Send for Chain {}
// SAFETY: as above.
unsafe impl Sync for Chain {}

/// Holds the queue order for a Present; makes the next buffer current when dropped.
pub(crate) struct PresentGuard<'a> {
    _order: Option<std::sync::MutexGuard<'a, ()>>,
    chain: &'a Chain,
}

impl Drop for PresentGuard<'_> {
    fn drop(&mut self) {
        let n = self.chain.count.load(Ordering::Relaxed).max(1);
        let c = self.chain.cur.load(Ordering::Relaxed);
        self.chain.cur.store((c + 1) % n, Ordering::Relaxed);
    }
}

impl Chain {
    /// Whether `dev` is one of our D3D12 command queues.
    pub(crate) fn is_our_queue(dev: &IUnknown) -> bool {
        dev.cast::<ID3D12CommandQueue>()
            .is_ok_and(|q| q.cast_object_ref::<D12Queue>().is_ok())
    }

    /// The chain for a swap chain whose "device" is one of our D3D12 queues, and the D3D11
    /// device it presents through.
    pub(crate) fn from_queue(dev: &IUnknown, count: u32) -> Option<(Chain, ID3D11Device)> {
        let queue: ID3D12CommandQueue = dev.cast().ok()?;
        let q = queue.cast_object_ref::<D12Queue>().ok()?;
        let d11: ID3D11Device = q.core.d11.cast().ok()?;
        log12(&format!("swap chain on a D3D12 queue, {count} buffers"));
        Some((
            Chain {
                core: q.core.clone(),
                device: q.device.clone(),
                queue: queue.clone(),
                qid: q.qid,
                bufs: Mutex::new(Vec::new()),
                cur: AtomicU32::new(0),
                count: AtomicU32::new(count),
                latency: Arc::default(),
            },
            d11,
        ))
    }

    pub(crate) fn current(&self) -> u32 {
        self.cur.load(Ordering::Relaxed)
    }

    /// Holds the queue order without advancing the current buffer (composition attach).
    pub(crate) fn order(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        self.core
            .replay
            .lock_counted(crate::bstats::Lock::Replay)
            .ok()
    }

    pub(crate) fn present_guard(&self) -> PresentGuard<'_> {
        PresentGuard {
            _order: self.order(),
            chain: self,
        }
    }

    /// ResizeBuffers: new buffers on next use, buffer 0 current (`count` 0: unchanged).
    /// The device's queue thread, when Presents run there (see `qthread`).
    pub(crate) fn queue_thread(&self) -> Option<&Arc<QueueThread>> {
        self.core.qthread.as_ref()
    }

    /// The queue this chain presents on, in the device's gates.
    pub(crate) fn queue_id(&self) -> u32 {
        self.qid
    }

    /// The device core (queue jobs).
    pub(crate) fn core(&self) -> &Arc<Core> {
        &self.core
    }

    /// The next buffer becomes current (a Present queued on the queue thread).
    pub(crate) fn advance(&self) {
        let n = self.count.load(Ordering::Relaxed).max(1);
        let c = self.cur.load(Ordering::Relaxed);
        self.cur.store((c + 1) % n, Ordering::Relaxed);
    }

    pub(crate) fn reset(&self, count: u32) {
        // queued Presents of the old buffers run first
        self.core.queue_drain();
        if let Ok(mut b) = self.bufs.lock() {
            b.clear();
        }
        if count != 0 {
            self.count.store(count, Ordering::Relaxed);
        }
        self.cur.store(0, Ordering::Relaxed);
    }

    fn entry(
        &self,
        i: u32,
        make: impl FnOnce() -> Result<ID3D11Texture2D>,
    ) -> Result<(ID3D11Texture2D, ID3D12Resource)> {
        let mut b = self.bufs.lock().map_err(|_| Error::from(E_FAIL))?;
        let i = i as usize;
        if b.len() <= i {
            b.resize(i + 1, None);
        }
        if let Some(e) = &b[i] {
            return Ok(e.clone());
        }
        let t = make()?;
        let r = D12Resource::create(self.device.clone(), ResInner::wrap_texture(&self.core, &t));
        b[i] = Some((t.clone(), r.clone()));
        Ok((t, r))
    }

    pub(crate) fn texture(
        &self,
        i: u32,
        make: impl FnOnce() -> Result<ID3D11Texture2D>,
    ) -> Result<ID3D11Texture2D> {
        self.entry(i, make).map(|e| e.0)
    }

    pub(crate) fn resource(
        &self,
        i: u32,
        make: impl FnOnce() -> Result<ID3D11Texture2D>,
    ) -> Result<ID3D12Resource> {
        self.entry(i, make).map(|e| e.1)
    }
}
