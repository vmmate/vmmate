//! An in-process stand-in for the native provider (tests, and feature w64-mock for the probe exe):
//! it answers vmm_w64_call and vmm_w64_probe from their x86 bodies with xtajit's semantics (RETURN:
//! eax; TAIL: write the tail record into the two TLS words and jump to a stub with the stack
//! untouched), so every face, vtable, stub and the creation rule run end to end without NDLL. It
//! follows the provider's rules that touch the faces: arguments decoded from esp with fault-safe
//! reads (validate before commit), handles with generations, faces in the slab after slab::FACES,
//! Release re-checked at 0 under its lock. It is not a D3D11 core: methods it does not model echo
//! their arguments into [log] and return a value derived from their id.
use super::rt::{InProc, entries, regions};
use super::*;
use abi::{Probe, WaitSlot, probe_kind, probe_mode, refusal};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// One call the mock served.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub id: u16,
    pub handle: u32,
    pub slots: Vec<u32>,
    pub data: Vec<u8>,
}

struct SwapChainMock {
    hwnd: u32,
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
    fullscreen: bool,
    target: u32,
    output: u32,
}

struct Live {
    object: usize,
    count: u32,
    faces: u32,
    context: u32,
    adapter: u32,
    parent: u32,
    swapchain: Option<SwapChainMock>,
    is_output: bool,
}

#[derive(Default)]
struct State {
    slots: Vec<(u32, Option<Live>)>,
    cursor: u32,
    log: Vec<Seen>,
    seq: u32,
}

static STATE: Mutex<State> = Mutex::new(State {
    slots: Vec::new(),
    cursor: 0,
    log: Vec::new(),
    seq: 0,
});

/// Knobs: the next WAIT_TAILS calls of method WAIT_METHOD (u32::MAX: any) tail to the wait stub
/// first; an argument read starting at AV_ALWAYS always fails (the repeat case).
pub static WAIT_TAILS: AtomicU32 = AtomicU32::new(0);
pub static WAIT_METHOD: AtomicU32 = AtomicU32::new(u32::MAX);
pub static AV_ALWAYS: AtomicU32 = AtomicU32::new(0);
/// Calls that named a stale, forged or foreign face.
pub static BAD_THIS: AtomicU32 = AtomicU32::new(0);
/// Decline every private call (the landed case: the x86 body answers).
pub static DECLINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Wait tails' kind (token_kind; FENCE by default), the lock word and value a LOCK wait names,
/// whether the next wait's slot is stale, and the method whose next call ends with a WAKE tail.
pub static WAIT_KIND: AtomicU32 = AtomicU32::new(abi::token_kind::FENCE);
pub static LOCK_WORD: AtomicU32 = AtomicU32::new(0);
pub static LOCK_VALUE: AtomicU32 = AtomicU32::new(0);
pub static STALE_SLOT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub static WAKE_METHOD: AtomicU32 = AtomicU32::new(u32::MAX);
/// The next wait tail finds no free slot and carries Token::STALE (rev 2.6).
pub static NO_SLOT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const WAIT_SLOT: u32 = 7;
const WAKE_SLOT: u32 = 9;

pub fn write_slot(index: u32, s: WaitSlot) -> Option<()> {
    let r = regions()?;
    let words = [
        s.seq,
        s.kind,
        s.word as u32,
        (s.word >> 32) as u32,
        s.value as u32,
        (s.value >> 32) as u32,
        s.handle as u32,
        (s.handle >> 32) as u32,
    ];
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    InProc
        .write(r.slab + abi::slab::WAIT_SLOTS + 32 * index, &bytes)
        .ok()
}

/// Probes the mock answered.
pub static PROBES: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
pub fn log() -> Vec<Seen> {
    STATE.lock().unwrap().log.clone()
}

#[cfg(test)]
pub fn clear_log() {
    STATE.lock().unwrap().log.clear();
}

#[cfg(test)]
pub fn live_devices() -> usize {
    let dev_obj = object_index("Device");
    STATE
        .lock()
        .unwrap()
        .slots
        .iter()
        .filter(|(_, l)| l.as_ref().is_some_and(|l| l.object == dev_obj))
        .count()
}

#[cfg(test)]
pub fn live_objects() -> usize {
    STATE
        .lock()
        .unwrap()
        .slots
        .iter()
        .filter(|(_, l)| l.is_some())
        .count()
}

fn ret(eax: u32) -> u64 {
    u64::from(eax)
}

fn tail_to(target: u32, w0: u32, w1: u32) -> u64 {
    let r = regions().expect("tail before regions");
    // SAFETY: this thread's TLS slots (indices < 64), as the provider writes them at teb32 + 0xE10.
    unsafe {
        *super::rt::tls_word(r.tls[1]) = w1;
        *super::rt::tls_word(r.tls[0]) = w0;
    }
    u64::from(target) << 32
}

fn av(id: u16, access: u16, addr: u32) -> u64 {
    tail_to(
        entries()[3],
        tail::word0(tail::AV, access, id) | tail::VIA_PRIVATE,
        addr,
    )
}

struct Copy {
    id: u16,
}

impl Copy {
    fn read(&self, addr: u32, out: &mut [u8]) -> Result<(), u64> {
        if addr != 0 && addr == AV_ALWAYS.load(Relaxed) {
            return Err(av(self.id, abi::access::READ, addr));
        }
        InProc
            .read(addr, out)
            .map_err(|a| av(self.id, abi::access::READ, a))
    }
    fn write(&self, addr: u32, src: &[u8]) -> Result<(), u64> {
        InProc
            .write(addr, src)
            .map_err(|a| av(self.id, abi::access::WRITE, a))
    }
}

fn vt_index(name: &str) -> usize {
    VTABLES
        .iter()
        .position(|(n, _)| *n == name)
        .expect("interface in VTABLES")
}

fn object_index(name: &str) -> usize {
    abi::methods::OBJECTS
        .iter()
        .position(|(n, _)| *n == name)
        .expect("object in OBJECTS")
}

/// Creates an object of OBJECTS row `object` with public count `count`: a 16-byte count block, then
/// one face per interface the row lists. Returns (handle, first face).
fn create(st: &mut State, object: usize, count: u32) -> Option<(u32, u32)> {
    let r = regions()?;
    let ifaces = abi::methods::OBJECTS[object].1;
    if st.cursor == 0 {
        st.cursor = r.slab + abi::slab::FACES;
    }
    let need = 16 + 16 * ifaces.len() as u32;
    let end = st.cursor.checked_add(need)?;
    if end > r.slab + super::rt::SLAB_LEN {
        return None;
    }
    let block = st.cursor;
    st.cursor = end;
    let slot = st
        .slots
        .iter()
        .position(|s| s.1.is_none())
        .unwrap_or_else(|| {
            st.slots.push((0, None));
            st.slots.len() - 1
        });
    st.slots[slot].0 = (st.slots[slot].0 + 1) & 0xfff;
    let handle = Handle::new(slot as u32 + 1, st.slots[slot].0).0;
    InProc.write(block, &count.to_le_bytes()).ok()?;
    for (k, name) in ifaces.iter().enumerate() {
        let vi = vt_index(name);
        let f = Face32 {
            vtbl: super::rt::vtbls()[vi],
            count: block,
            handle,
            kind: face_flags::NATIVE | (vi as u32) << 16,
        };
        let words = [f.vtbl, f.count, f.handle, f.kind];
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        InProc.write(block + 16 + 16 * k as u32, &bytes).ok()?;
    }
    st.slots[slot].1 = Some(Live {
        object,
        count: block,
        faces: block + 16,
        context: 0,
        adapter: 0,
        parent: 0,
        swapchain: None,
        is_output: false,
    });
    Some((handle, block + 16))
}

/// Output desktop rectangle reported by the mock's `IDXGIOutput::GetDesc` (right, bottom).
pub static OUTPUT_SIZE: Mutex<(i32, i32)> = Mutex::new((800, 600));

/// Creates a single-face object (e.g. SwapChain with IDXGISwapChain4, or Output with IDXGIOutput6),
/// matching `vmmate-d3d-ndll`'s face layout.
fn create_single(
    st: &mut State,
    object: usize,
    vtable_name: &str,
    count: u32,
) -> Option<(u32, u32)> {
    let r = regions()?;
    if st.cursor == 0 {
        st.cursor = r.slab + abi::slab::FACES;
    }
    let need = 32u32;
    let end = st.cursor.checked_add(need)?;
    if end > r.slab + super::rt::SLAB_LEN {
        return None;
    }
    let block = st.cursor;
    st.cursor = end;
    let slot = st
        .slots
        .iter()
        .position(|s| s.1.is_none())
        .unwrap_or_else(|| {
            st.slots.push((0, None));
            st.slots.len() - 1
        });
    st.slots[slot].0 = (st.slots[slot].0 + 1) & 0xfff;
    let handle = Handle::new(slot as u32 + 1, st.slots[slot].0).0;
    InProc.write(block, &count.to_le_bytes()).ok()?;
    let vi = vt_index(vtable_name);
    let f = Face32 {
        vtbl: super::rt::vtbls()[vi],
        count: block,
        handle,
        kind: face_flags::NATIVE | (vi as u32) << 16,
    };
    let words = [f.vtbl, f.count, f.handle, f.kind];
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    InProc.write(block + 16, &bytes).ok()?;
    st.slots[slot].1 = Some(Live {
        object,
        count: block,
        faces: block + 16,
        context: 0,
        adapter: 0,
        parent: 0,
        swapchain: None,
        is_output: false,
    });
    Some((handle, block + 16))
}

fn addref_face(face_addr: u32) {
    if let Some(f) = face_at(face_addr)
        && f.count != 0
    {
        // SAFETY: `face_addr` is a live face in the slab; its count word is 4-aligned.
        unsafe { (*(f.count as *const AtomicU32)).fetch_add(1, Relaxed) };
    }
}

fn release_hold(st: &mut State, mut face_addr: u32) {
    while face_addr != 0 {
        let Some(f) = face_at(face_addr) else {
            break;
        };
        let Some(l) = live(st, &f) else {
            break;
        };
        // SAFETY: `l.count` is the live object's 4-aligned count word in the slab.
        let prev = unsafe { (*(l.count as *const AtomicU32)).fetch_sub(1, Relaxed) };
        if prev != 1 {
            break;
        }
        let (object, faces, is_sc, is_output, next) = (
            l.object,
            l.faces,
            l.swapchain.is_some(),
            l.is_output,
            if l.adapter != 0 { l.adapter } else { l.parent },
        );
        let nfaces = if is_sc || is_output {
            1
        } else {
            abi::methods::OBJECTS[object].1.len() as u32
        };
        for k in 0..nfaces {
            let kind_at = faces + 16 * k + 12;
            let mut b = [0u8; 4];
            let _ = InProc.read(kind_at, &mut b);
            let _ = InProc.write(
                kind_at,
                &(u32::from_le_bytes(b) | face_flags::DEAD).to_le_bytes(),
            );
        }
        let slot = Handle(f.handle).slot() as usize - 1;
        st.slots[slot].1 = None;
        face_addr = next;
    }
}

fn create_swapchain_mock(st: &mut State, desc_bytes: &[u8; 60]) -> Option<u32> {
    let dw = |i: usize| {
        u32::from_le_bytes([
            desc_bytes[4 * i],
            desc_bytes[4 * i + 1],
            desc_bytes[4 * i + 2],
            desc_bytes[4 * i + 3],
        ])
    };
    let sc_obj = object_index("SwapChain");
    let (sc_handle, sc_face) = create_single(st, sc_obj, "IDXGISwapChain4", 1)?;
    let slot = Handle(sc_handle).slot() as usize - 1;
    if let Some(live_sc) = st.slots[slot].1.as_mut() {
        live_sc.swapchain = Some(SwapChainMock {
            hwnd: dw(11),
            width: dw(0).max(1),
            height: dw(1).max(1),
            format: dw(4),
            flags: dw(14),
            fullscreen: false,
            target: 0,
            output: 0,
        });
    }
    Some(sc_face)
}

fn live<'a>(st: &'a mut State, face: &Face32) -> Option<&'a mut Live> {
    let h = Handle(face.handle);
    let (generation, l) = st.slots.get_mut(h.slot().checked_sub(1)? as usize)?;
    (*generation == h.generation()).then_some(l.as_mut()?)
}

fn face_for(object: usize, faces: u32, iface: &str) -> Option<u32> {
    if iface == "IUnknown" {
        return Some(faces);
    }
    abi::methods::OBJECTS[object]
        .1
        .iter()
        .position(|n| *n == iface)
        .map(|k| faces + 16 * k as u32)
}

fn iid_name(g: &[u8; 16]) -> Option<&'static str> {
    use windows::Win32::Graphics::{Direct3D11::*, Dxgi::*};
    use windows_core::{GUID, IUnknown, Interface};
    let g = GUID {
        data1: u32::from_le_bytes([g[0], g[1], g[2], g[3]]),
        data2: u16::from_le_bytes([g[4], g[5]]),
        data3: u16::from_le_bytes([g[6], g[7]]),
        data4: [g[8], g[9], g[10], g[11], g[12], g[13], g[14], g[15]],
    };
    let table: [(GUID, &str); 21] = [
        (IUnknown::IID, "IUnknown"),
        (IDXGIObject::IID, "IDXGIObject"),
        (IDXGIFactory::IID, "IDXGIFactory"),
        (IDXGIFactory1::IID, "IDXGIFactory1"),
        (IDXGIFactory2::IID, "IDXGIFactory2"),
        (IDXGIAdapter::IID, "IDXGIAdapter"),
        (IDXGIAdapter1::IID, "IDXGIAdapter1"),
        (IDXGIOutput::IID, "IDXGIOutput"),
        (IDXGISwapChain::IID, "IDXGISwapChain"),
        (IDXGISwapChain1::IID, "IDXGISwapChain1"),
        (IDXGISwapChain2::IID, "IDXGISwapChain2"),
        (IDXGISwapChain3::IID, "IDXGISwapChain3"),
        (IDXGISwapChain4::IID, "IDXGISwapChain4"),
        (IDXGIDevice::IID, "IDXGIDevice"),
        (ID3D11Device::IID, "ID3D11Device"),
        (ID3D11Device1::IID, "ID3D11Device1"),
        (ID3D11DeviceChild::IID, "ID3D11DeviceChild"),
        (ID3D11DeviceContext::IID, "ID3D11DeviceContext"),
        (ID3D11DeviceContext1::IID, "ID3D11DeviceContext1"),
        (ID3D11Buffer::IID, "ID3D11Buffer"),
        (ID3D11Resource::IID, "ID3D11Resource"),
    ];
    table.iter().find(|(i, _)| *i == g).map(|(_, n)| *n)
}

/// The provider side of vmm_w64_call (args: method id, its entry esp, the result buffer). None:
/// decline (the x86 body's own answer runs).
pub fn provider_call(id: u32, esp: u32, res: u32, _entry: u32) -> Option<u64> {
    if DECLINE.load(Relaxed) {
        return None;
    }
    if id == u32::from(abi::DXGI_DISPLAY) {
        let blk = match read_u32(&InProc, esp.wrapping_add(4)) {
            Ok(b) => b,
            Err(a) => return Some(av(abi::DXGI_DISPLAY, abi::access::READ, a)),
        };
        STATE.lock().unwrap().log.push(Seen {
            id: abi::DXGI_DISPLAY,
            handle: 0,
            slots: vec![blk],
            data: Vec::new(),
        });
        return Some(ret(if blk == 0 { 0x8007_0057 } else { 0 }));
    }
    if let Some(r) = d9_call(id, esp) {
        return Some(r);
    }
    let m = METHODS.get(id as usize)?;
    let id16 = id as u16;
    let c = Copy { id: id16 };
    let f = match read_frame(id, esp, &InProc) {
        Ok(f) => f,
        Err(FrameErr::Fault(a)) => return Some(av(id16, abi::access::READ, a)),
        Err(_) => return Some(ret(0x8007_0057)),
    };
    let wm = WAIT_METHOD.load(Relaxed);
    if (wm == u32::MAX || wm == id) && WAIT_TAILS.load(Relaxed) > 0 {
        WAIT_TAILS.fetch_sub(1, Relaxed);
        let mut st = STATE.lock().unwrap();
        st.seq = (st.seq + 1) & 0x3f_ffff;
        let kind = WAIT_KIND.load(Relaxed);
        let token = if NO_SLOT.swap(false, Relaxed) {
            abi::Token::STALE
        } else {
            abi::Token::new(kind, WAIT_SLOT, st.seq)
        };
        let stale = STALE_SLOT.swap(false, Relaxed);
        let seq = if stale { st.seq ^ 1 } else { st.seq };
        let word = u64::from(LOCK_WORD.load(Relaxed));
        let value = u64::from(LOCK_VALUE.load(Relaxed));
        write_slot(
            WAIT_SLOT,
            WaitSlot {
                seq,
                kind,
                word,
                value,
                handle: 0,
            },
        )?;
        return Some(tail_to(
            entries()[2],
            tail::word0(tail::WAIT, 0, id16) | tail::VIA_PRIVATE,
            token.0,
        ));
    }
    let bad = |m: &Method| {
        BAD_THIS.fetch_add(1, Relaxed);
        Some(ret(if m.ret == Ret::Hresult {
            0x8007_0057
        } else {
            0
        }))
    };
    let dir = super::rt::dir();
    let Ok(Obj::Native { face, .. }) = classify(f.this, &dir, &InProc) else {
        return bad(m);
    };
    let mut st = STATE.lock().unwrap();
    let Some(l) = live(&mut st, &face) else {
        drop(st);
        return bad(m);
    };
    let (object, count, context, adapter, parent, faces, is_sc, is_output) = (
        l.object,
        l.count,
        l.context,
        l.adapter,
        l.parent,
        l.faces,
        l.swapchain.is_some(),
        l.is_output,
    );
    let slots = f.slots[..f.nslots].to_vec();
    let mut data = Vec::new();
    let eax = match (m.iface, m.name) {
        ("IUnknown", "QueryInterface") => {
            let mut g = [0u8; 16];
            if let Err(t) = c.read(f.slots[0], &mut g) {
                return Some(t);
            }
            if let Err(t) = c.write(f.slots[1], &[0; 4]) {
                return Some(t);
            }
            let target_face = iid_name(&g).and_then(|n| {
                if is_sc
                    && matches!(
                        n,
                        "IUnknown"
                            | "IDXGIObject"
                            | "IDXGISwapChain"
                            | "IDXGISwapChain1"
                            | "IDXGISwapChain2"
                            | "IDXGISwapChain3"
                            | "IDXGISwapChain4"
                    )
                {
                    Some(faces)
                } else if is_output && matches!(n, "IUnknown" | "IDXGIObject" | "IDXGIOutput") {
                    Some(faces)
                } else {
                    face_for(object, faces, n)
                }
            });
            match target_face {
                Some(face) => {
                    let _ = InProc.write(f.slots[1], &face.to_le_bytes());
                    // SAFETY: the count word is in the slab (classify checked it), 4-aligned.
                    unsafe {
                        (*(count as *const std::sync::atomic::AtomicU32)).fetch_add(1, Relaxed)
                    };
                    0
                }
                None => 0x8000_4002,
            }
        }
        ("IUnknown", "Release") => {
            // SAFETY: as above.
            let now = unsafe { (*(count as *const std::sync::atomic::AtomicU32)).load(Relaxed) };
            if now == 0 {
                let nfaces = if is_sc || is_output {
                    1
                } else {
                    abi::methods::OBJECTS[object].1.len() as u32
                };
                for k in 0..nfaces {
                    let kind_at = faces + 16 * k + 12;
                    let mut b = [0u8; 4];
                    let _ = InProc.read(kind_at, &mut b);
                    let _ = InProc.write(
                        kind_at,
                        &(u32::from_le_bytes(b) | face_flags::DEAD).to_le_bytes(),
                    );
                }
                let slot = Handle(face.handle).slot() as usize - 1;
                st.slots[slot].1 = None;
                release_hold(&mut st, adapter);
                release_hold(&mut st, parent);
            }
            now
        }
        ("IDXGIFactory", "CreateSwapChain") => {
            if f.slots[0] == 0 || f.slots[1] == 0 || f.slots[2] == 0 {
                0x8007_0057
            } else {
                let mut desc_bytes = [0u8; 60];
                if let Err(t) = c.read(f.slots[1], &mut desc_bytes) {
                    return Some(t);
                }
                if let Err(t) = c.write(f.slots[2], &[0; 4]) {
                    return Some(t);
                }
                let dw = |i: usize| {
                    u32::from_le_bytes([
                        desc_bytes[4 * i],
                        desc_bytes[4 * i + 1],
                        desc_bytes[4 * i + 2],
                        desc_bytes[4 * i + 3],
                    ])
                };
                let count = dw(10);
                let fx = dw(13);
                let flip = matches!(fx, 3 | 4);
                if !matches!(fx, 0 | 1 | 3 | 4) || count == 0 || count > 16 || (flip && count < 2) {
                    0x887a_0001
                } else {
                    match create_swapchain_mock(&mut st, &desc_bytes) {
                        Some(sc_face) => {
                            let _ = InProc.write(f.slots[2], &sc_face.to_le_bytes());
                            0
                        }
                        None => 0x8007_000e,
                    }
                }
            }
        }
        ("IDXGISwapChain1", "GetHwnd") if is_sc => {
            if let Err(t) = c.write(f.slots[0], &[0; 4]) {
                return Some(t);
            }
            let hwnd = live(&mut st, &face)
                .and_then(|l| l.swapchain.as_ref())
                .map_or(0, |s| s.hwnd);
            let _ = InProc.write(f.slots[0], &hwnd.to_le_bytes());
            0
        }
        ("IDXGISwapChain1", "GetDesc1") if is_sc => {
            let (w, h, fmt, fl) = live(&mut st, &face)
                .and_then(|l| l.swapchain.as_ref())
                .map_or((0, 0, 0, 0), |s| (s.width, s.height, s.format, s.flags));
            let words = [w, h, fmt, 0, 1, 0, 0x20, 1, 0, 0, 0, fl];
            let bytes: Vec<u8> = words.iter().flat_map(|x| x.to_le_bytes()).collect();
            if let Err(t) = c.write(f.slots[0], &bytes) {
                return Some(t);
            }
            0
        }
        ("IDXGISwapChain", "GetContainingOutput") if is_sc => {
            if let Err(t) = c.write(f.slots[0], &[0; 4]) {
                return Some(t);
            }
            let existing = live(&mut st, &face)
                .and_then(|l| l.swapchain.as_ref())
                .map_or(0, |s| s.output);
            let existing_alive =
                existing != 0 && face_at(existing).is_some_and(|of| live(&mut st, &of).is_some());
            let out_face = if existing_alive {
                let block = face_at(existing).map_or(0, |of| of.count);
                if block != 0 {
                    // SAFETY: output's count word in the slab.
                    unsafe {
                        (*(block as *const std::sync::atomic::AtomicU32)).fetch_add(1, Relaxed)
                    };
                }
                existing
            } else {
                let out_obj = object_index("Output");
                match create_single(&mut st, out_obj, "IDXGIOutput", 1) {
                    Some((oh, oface)) => {
                        let oslot = Handle(oh).slot() as usize - 1;
                        if let Some(lo) = st.slots[oslot].1.as_mut() {
                            lo.is_output = true;
                        }
                        if let Some(sc) = live(&mut st, &face).and_then(|l| l.swapchain.as_mut()) {
                            sc.output = oface;
                        }
                        oface
                    }
                    None => return Some(ret(0x8007_000e)),
                }
            };
            let _ = InProc.write(f.slots[0], &out_face.to_le_bytes());
            0
        }
        ("IDXGISwapChain", "SetFullscreenState") if is_sc => {
            let full = f.slots[0] != 0;
            let target = f.slots[1];
            if !full && target != 0 {
                0x887a_0001
            } else {
                if let Some(sc) = live(&mut st, &face).and_then(|l| l.swapchain.as_mut()) {
                    sc.fullscreen = full;
                    sc.target = if full { target } else { 0 };
                }
                0
            }
        }
        ("IDXGISwapChain", "GetFullscreenState") if is_sc => {
            let (full, target) = live(&mut st, &face)
                .and_then(|l| l.swapchain.as_ref())
                .map_or((false, 0), |s| (s.fullscreen, s.target));
            if f.slots[0] != 0
                && let Err(t) = c.write(f.slots[0], &u32::from(full).to_le_bytes())
            {
                return Some(t);
            }
            if f.slots[1] != 0 {
                if let Err(t) = c.write(f.slots[1], &target.to_le_bytes()) {
                    return Some(t);
                }
                if target != 0
                    && let Some(of) = face_at(target)
                {
                    // SAFETY: output's count word in the slab.
                    unsafe {
                        (*(of.count as *const std::sync::atomic::AtomicU32)).fetch_add(1, Relaxed)
                    };
                }
            }
            0
        }
        ("IDXGIOutput", "GetDesc") if is_output => {
            use windows::Win32::Foundation::{RECT, TRUE};
            use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY;
            use windows::Win32::Graphics::Dxgi::DXGI_OUTPUT_DESC;
            let (w, h) = *OUTPUT_SIZE.lock().unwrap();
            let desc = DXGI_OUTPUT_DESC {
                DesktopCoordinates: RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                },
                AttachedToDesktop: TRUE,
                Rotation: DXGI_MODE_ROTATION_IDENTITY,
                ..Default::default()
            };
            // SAFETY: DXGI_OUTPUT_DESC is a plain repr(C) struct.
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    (&raw const desc).cast::<u8>(),
                    std::mem::size_of::<DXGI_OUTPUT_DESC>(),
                )
            };
            if let Err(t) = c.write(f.slots[0], bytes) {
                return Some(t);
            }
            0
        }
        ("IDXGIDevice", "GetAdapter") if adapter != 0 => {
            if f.slots[0] == 0 {
                0x8007_0057
            } else {
                if let Err(t) = c.write(f.slots[0], &[0; 4]) {
                    return Some(t);
                }
                if face_at(adapter).is_some_and(|af| live(&mut st, &af).is_some()) {
                    addref_face(adapter);
                    let _ = InProc.write(f.slots[0], &adapter.to_le_bytes());
                    0
                } else {
                    0x8007_0057
                }
            }
        }
        ("IDXGIObject", "GetParent") if parent != 0 => {
            if f.slots[0] == 0 || f.slots[1] == 0 {
                0x8007_0057
            } else {
                let mut g = [0u8; 16];
                if let Err(t) = c.read(f.slots[0], &mut g) {
                    return Some(t);
                }
                if let Err(t) = c.write(f.slots[1], &[0; 4]) {
                    return Some(t);
                }
                let target_face = face_at(parent)
                    .and_then(|pf| live(&mut st, &pf).map(|pl| (pl.object, pl.faces, pl.count)))
                    .and_then(|(pobj, pfaces, pcount)| {
                        iid_name(&g)
                            .and_then(|n| face_for(pobj, pfaces, n))
                            .map(|tf| (tf, pcount))
                    });
                match target_face {
                    Some((tf, pcount)) => {
                        let _ = InProc.write(f.slots[1], &tf.to_le_bytes());
                        // SAFETY: the parent's count word is in the slab, 4-aligned.
                        unsafe { (*(pcount as *const AtomicU32)).fetch_add(1, Relaxed) };
                        0
                    }
                    None => 0x8000_4002,
                }
            }
        }
        ("ID3D11Device", "GetImmediateContext") => {
            if let Err(t) = c.write(f.slots[0], &[0; 4]) {
                return Some(t);
            }
            let _ = InProc.write(f.slots[0], &context.to_le_bytes());
            let block = face_at(context).map_or(0, |f| f.count);
            if block != 0 {
                // SAFETY: the context's count word, in the slab.
                unsafe { (*(block as *const std::sync::atomic::AtomicU32)).fetch_add(1, Relaxed) };
            }
            0
        }
        ("IDXGIFactory", "EnumAdapters") | ("IDXGIFactory1", "EnumAdapters1") => {
            if let Err(t) = c.write(f.slots[1], &[0; 4]) {
                return Some(t);
            }
            if f.slots[0] != 0 {
                0x887a_0002
            } else {
                let want = if m.name == "EnumAdapters1" {
                    "IDXGIAdapter1"
                } else {
                    "IDXGIAdapter"
                };
                let adapter_obj = object_index("Adapter");
                match create(&mut st, adapter_obj, 1)
                    .and_then(|(ah, first)| face_for(adapter_obj, first, want).map(|af| (ah, af)))
                {
                    Some((ah, af)) => {
                        let aslot = Handle(ah).slot() as usize - 1;
                        if let Some(la) = st.slots[aslot].1.as_mut() {
                            la.parent = faces;
                        }
                        // SAFETY: this factory's count word is in the slab, 4-aligned.
                        unsafe { (*(count as *const AtomicU32)).fetch_add(1, Relaxed) };
                        let _ = InProc.write(f.slots[1], &af.to_le_bytes());
                        0
                    }
                    None => 0x8007_000e,
                }
            }
        }
        ("ID3D11DeviceContext", "RSSetViewports") => {
            let n = f.slots[0].min(16);
            data = vec![0u8; 24 * n as usize];
            if let Err(t) = c.read(f.slots[1], &mut data) {
                return Some(t);
            }
            0
        }
        _ => {
            match m.ret {
                Ret::U64 => {
                    let v = 0x1234_5678_0000_0000u64 | u64::from(id);
                    if let Err(t) = c.write(res, &v.to_le_bytes()) {
                        return Some(t);
                    }
                }
                Ret::F32 => {
                    if let Err(t) = c.write(res, &(id as f32).to_bits().to_le_bytes()) {
                        return Some(t);
                    }
                }
                _ => {}
            }
            match m.ret {
                Ret::Void => 0,
                _ => 0x4000_0000 | id,
            }
        }
    };
    if WAKE_METHOD.load(Relaxed) == id {
        WAKE_METHOD.store(u32::MAX, Relaxed);
        let word = u64::from(LOCK_WORD.load(Relaxed));
        write_slot(
            WAKE_SLOT,
            WaitSlot {
                seq: 0,
                kind: abi::token_kind::LOCK,
                word,
                value: 0,
                handle: 0,
            },
        )?;
        st.log.push(Seen {
            id: id16,
            handle: face.handle,
            slots,
            data,
        });
        return Some(tail_to(
            entries()[4],
            tail::wake_word0(WAKE_SLOT, true, id16),
            eax,
        ));
    }
    st.log.push(Seen {
        id: id16,
        handle: face.handle,
        slots,
        data,
    });
    Some(ret(eax))
}

/// The provider side of vmm_w64_probe (rev 2): args[0] is the creation call's argument block. It
/// accepts what the mock covers (with a NULL adapter no DEBUG or VIDEO_SUPPORT flag; with a
/// native adapter both are accepted and driver must be UNKNOWN; a feature level up to 11_0, no
/// adapter or a native one), creates the objects and writes the outs; a refusal returns S_OK with
/// mode I686 and writes nothing.
pub fn provider_probe(req: u32) -> Option<u32> {
    PROBES.fetch_add(1, Relaxed);
    let mut b = [0u8; size_of::<Probe>()];
    InProc.read(req, &mut b).ok()?;
    let w = |i: usize| u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
    let answer = |mode: u32, why: u32, hr: u32| {
        let _ = InProc.write(req + 76, &mode.to_le_bytes());
        let _ = InProc.write(req + 80, &why.to_le_bytes());
        Some(hr)
    };
    let refuse = |why: u32| answer(probe_mode::I686, why, 0);
    let (contract, kind, argblock) = (w(0), w(1), w(8));
    if contract != abi::CONTRACT {
        return refuse(refusal::CONTRACT);
    }
    if kind == probe_kind::D3D9_DEVICE {
        let args: [u32; 8] = std::array::from_fn(|i| w(8 + i));
        return match d9_probe(args, w(6), w(7)) {
            Some(hr) => answer(probe_mode::NATIVE, refusal::NONE, hr),
            None => refuse(refusal::UNCOVERED),
        };
    }
    let arg = |i: u32| read_u32(&InProc, argblock.wrapping_add(4 * i)).unwrap_or(0);
    let mut st = STATE.lock().unwrap();
    if matches!(kind, probe_kind::FACTORY | probe_kind::FACTORY2) {
        let k = u32::from(kind == probe_kind::FACTORY2);
        let (riid, pp) = (arg(k), arg(k + 1));
        let mut g = [0u8; 16];
        if InProc.read(riid, &mut g).is_err() || InProc.write(pp, &[0; 4]).is_err() {
            return answer(probe_mode::NATIVE, refusal::NONE, 0x8007_0057);
        }
        let factory = object_index("Factory");
        let Some((_, face)) = create(&mut st, factory, 1) else {
            return refuse(refusal::UNCOVERED);
        };
        let hr = match iid_name(&g).and_then(|n| face_for(factory, face, n)) {
            Some(f) => {
                let _ = InProc.write(pp, &f.to_le_bytes());
                0
            }
            None => 0x8000_4002,
        };
        return answer(probe_mode::NATIVE, refusal::NONE, hr);
    }
    if kind == probe_kind::DEVICE_AND_SWAPCHAIN && arg(7) != 0 {
        return refuse(refusal::UNCOVERED);
    }
    let (adapter, driver, flags, levels, nlevels) = (arg(0), arg(1), arg(3), arg(4), arg(5));
    let adapter_face = if adapter != 0 {
        let dir = super::rt::dir();
        let adapter_obj = object_index("Adapter");
        match classify(adapter, &dir, &InProc) {
            Ok(Obj::Native { face, .. }) => {
                match live(&mut st, &face).filter(|l| l.object == adapter_obj) {
                    Some(l) => face_for(adapter_obj, l.faces, "IDXGIAdapter"),
                    None => return refuse(refusal::CROSS_MODE),
                }
            }
            _ => return refuse(refusal::CROSS_MODE),
        }
    } else {
        None
    };
    if adapter_face.is_some() && driver != 0 {
        return refuse(refusal::UNCOVERED);
    }
    if adapter_face.is_none() && flags & (0x2 | 0x800) != 0 {
        return refuse(refusal::UNCOVERED);
    }
    let level = if levels == 0 || nlevels == 0 {
        0xb000
    } else {
        let picked = (0..nlevels.min(16))
            .filter_map(|i| read_u32(&InProc, levels.wrapping_add(4 * i)).ok())
            .find(|&l| l <= 0xb000);
        match picked {
            Some(l) => l,
            None => return refuse(refusal::UNCOVERED),
        }
    };
    let base = if kind == probe_kind::DEVICE_AND_SWAPCHAIN {
        9
    } else {
        7
    };
    let (pdev, plevel, pctx) = (arg(base), arg(base + 1), arg(base + 2));
    if pdev == 0 {
        if plevel != 0 {
            let _ = InProc.write(plevel, &level.to_le_bytes());
        }
        return answer(probe_mode::NATIVE, refusal::NONE, 1);
    }
    let context = object_index("Context");
    let Some(ctx) = create(&mut st, context, u32::from(pctx != 0))
        .and_then(|(_, first)| face_for(context, first, "ID3D11DeviceContext"))
    else {
        return refuse(refusal::UNCOVERED);
    };
    let Some((_, dev)) = create(&mut st, object_index("Device"), 1) else {
        return refuse(refusal::UNCOVERED);
    };
    if let Some(af) = adapter_face {
        addref_face(af);
    }
    if let Some(l) = live(&mut st, &face_at(dev)?) {
        l.context = ctx;
        l.adapter = adapter_face.unwrap_or(0);
    }
    for (p, v) in [(pdev, dev), (plevel, level), (pctx, ctx)] {
        if p != 0 {
            let _ = InProc.write(p, &v.to_le_bytes());
        }
    }
    answer(probe_mode::NATIVE, refusal::NONE, 0)
}

/// Tests: one more face of a live object (handle, count word) for vtable row `vi`, in the slab.
#[cfg(test)]
pub fn extra_face(of: u32, vi: usize) -> u32 {
    let f = face_at(of).expect("a face");
    let mut st = STATE.lock().unwrap();
    let at = st.cursor;
    st.cursor += 16;
    let words = [
        super::rt::vtbls()[vi],
        f.count,
        f.handle,
        face_flags::NATIVE | (vi as u32) << 16,
    ];
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    InProc.write(at, &bytes).expect("slab");
    at
}

pub fn face_at(addr: u32) -> Option<Face32> {
    let mut b = [0u8; 16];
    InProc.read(addr, &mut b).ok()?;
    let w = |i: usize| u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
    Some(Face32 {
        vtbl: w(0),
        count: w(1),
        handle: w(2),
        kind: w(3),
    })
}

/// D9N §6f S3: the mock's native Direct3D 9 devices. It serves what the i686 side needs of a
/// provider: the kind-5 probe (one device face, count 1, the d9 block and companion recorded),
/// the private steps (logged with their argument; RESET_PREPARE writes RESETTING, SETTLE and FAILED
/// clear it), QueryInterface on the device face, and the final Release, which queues the DEVICE
/// teardown entry in the block and ends with a WAKE tail of slot kind TEARDOWN, as S1's
/// final_teardown does. Every other row it logs and answers S_OK.
struct Dev9 {
    handle: u32,
    count: u32,
    face: u32,
    block: u32,
    companion: u32,
}

static DEV9: Mutex<Vec<Dev9>> = Mutex::new(Vec::new());
/// The probe accepts D3D9 devices (off: refused UNCOVERED, as the provider until S2's coverage, so
/// the i686 Direct3D 9 suites keep today's device).
pub static D9_ACCEPT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// A private id that answers D3DERR_INVALIDCALL once.
pub static D9_FAIL: AtomicU32 = AtomicU32::new(0);
/// A private id during which the mock calls the device's TestCooperativeLevel export on this
/// thread (the app's WndProc re-entering the device inside a Reset step); its eax goes to
/// [D9_REENTERED].
pub static D9_REENTER: AtomicU32 = AtomicU32::new(0);
/// With [D9_REENTER]: the re-entering call is the device's Reset export (zeroed present
/// parameters) instead of TestCooperativeLevel, as a WndProc that resets the device would.
pub static D9_REENTER_RESET: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub static D9_REENTERED: AtomicU32 = AtomicU32::new(u32::MAX);
/// (id, args[0]) of every D3D9 call the mock served, and the PRESENT_COMMIT records' SYNC and HWND.
pub static D9_LOG: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());
pub static D9_PRESENTS: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());
const D9_SLOT: u32 = 11;

fn d9_probe(a: [u32; 8], block: u32, block_len: u32) -> Option<u32> {
    use abi::d9::probe_args as pa;
    if !D9_ACCEPT.load(Relaxed)
        || block == 0
        || block_len < abi::d9::BLOCK_LEN
        || a[pa::DEVICE_TYPE] != 1
        || a[pa::OUT] == 0
    {
        return None;
    }
    let mut st = STATE.lock().unwrap();
    let r = regions()?;
    if st.cursor == 0 {
        st.cursor = r.slab + abi::slab::FACES;
    }
    let count = st.cursor;
    st.cursor += 32;
    drop(st);
    let mut d = DEV9.lock().unwrap();
    let handle = Handle::new(0x8_0000 + d.len() as u32, 1).0;
    let vi = vt_index("IDirect3DDevice9Ex");
    let words = [
        1,
        0,
        0,
        0,
        super::rt::vtbls()[vi],
        count,
        handle,
        face_flags::NATIVE | (vi as u32) << 16,
    ];
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    InProc.write(count, &bytes).ok()?;
    InProc.write(a[pa::OUT], &(count + 16).to_le_bytes()).ok()?;
    d.push(Dev9 {
        handle,
        count,
        face: count + 16,
        block,
        companion: a[pa::COMPANION],
    });
    Some(0)
}

fn d9_call(id: u32, esp: u32) -> Option<u64> {
    let private = super::d9::is_private9(id as u16);
    if !private
        && METHODS
            .get(id as usize)
            .is_none_or(|m| m.id < abi::methods::FIRST9 && m.iface != "IUnknown")
    {
        return None;
    }
    let this = read_u32(&InProc, esp.wrapping_add(4)).ok()?;
    let arg = read_u32(&InProc, esp.wrapping_add(8)).unwrap_or(0);
    let face = face_at(this)?;
    let (count, block, companion, face_addr) = {
        let d = DEV9.lock().unwrap();
        let x = d.iter().find(|x| x.handle == face.handle)?;
        (x.count, x.block, x.companion, x.face)
    };
    D9_LOG.lock().unwrap().push((id, arg));
    let word = |off: u32| {
        // SAFETY: a word of the device's d9 block (the i686 side's VirtualAlloc, alive while the
        // mock device is).
        unsafe { &*((block + off) as usize as *const AtomicU32) }
    };
    if private {
        use abi::d9::private as p;
        #[cfg(test)]
        if D9_REENTER.load(Relaxed) == id {
            D9_REENTER.store(0, Relaxed);
            if D9_REENTER_RESET.swap(false, Relaxed) {
                let reset = super::rt::exports()
                    [usize::from(super::d9::id_of("IDirect3DDevice9", "Reset")?)];
                let pp = [0u32; 14];
                // SAFETY: the generated export (stdcall, this and a D3DPRESENT_PARAMETERS*).
                let f: extern "stdcall" fn(u32, u32) -> u32 =
                    unsafe { std::mem::transmute(reset as usize) };
                D9_REENTERED.store(f(this, pp.as_ptr() as usize as u32), Relaxed);
            } else {
                let tcl = super::rt::exports()[usize::from(super::d9::id_of(
                    "IDirect3DDevice9",
                    "TestCooperativeLevel",
                )?)];
                // SAFETY: the generated export (stdcall, this only).
                let f: extern "stdcall" fn(u32) -> u32 =
                    unsafe { std::mem::transmute(tcl as usize) };
                D9_REENTERED.store(f(this), Relaxed);
            }
        }
        match id as u16 {
            p::RESET_PREPARE => {
                // SAFETY: GetCurrentThreadId has no preconditions.
                let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
                word(abi::d9::RESETTING).store(tid, Relaxed);
            }
            p::RESET_SETTLE | p::RESET_FAILED => word(abi::d9::RESETTING).store(0, Relaxed),
            p::PRESENT_COMMIT => {
                let sync = read_u32(&InProc, arg + abi::d9::present::SYNC).unwrap_or(u32::MAX);
                let hwnd = read_u32(&InProc, arg + abi::d9::present::HWND).unwrap_or(0);
                D9_PRESENTS.lock().unwrap().push((sync, hwnd));
            }
            _ => {}
        }
        if D9_FAIL.load(Relaxed) == id {
            D9_FAIL.store(0, Relaxed);
            return Some(ret(0x8876_086c));
        }
        return Some(ret(0));
    }
    let m = &METHODS[id as usize];
    let cw = || {
        // SAFETY: the device's count word in the slab.
        unsafe { &*(count as usize as *const AtomicU32) }
    };
    match (m.iface, m.name) {
        ("IUnknown", "QueryInterface") => {
            let out = read_u32(&InProc, esp + 12).ok()?;
            InProc.write(out, &face_addr.to_le_bytes()).ok()?;
            cw().fetch_add(1, Relaxed);
            Some(ret(0))
        }
        ("IUnknown", "Release") if cw().load(Relaxed) == 0 => {
            let _ = InProc.write(
                face_addr + 12,
                &(face.kind | face_flags::DEAD).to_le_bytes(),
            );
            DEV9.lock().unwrap().retain(|x| x.handle != face.handle);
            let q = block + abi::d9::TEARDOWN;
            let head = word(abi::d9::TEARDOWN).load(Relaxed);
            let e = q + 8 + (head % abi::d9::TEARDOWN_SLOTS) * 8;
            InProc
                .write(e, &abi::d9::teardown::DEVICE.to_le_bytes())
                .ok()?;
            InProc.write(e + 4, &companion.to_le_bytes()).ok()?;
            word(abi::d9::TEARDOWN)
                .store(head.wrapping_add(1), std::sync::atomic::Ordering::Release);
            write_slot(
                D9_SLOT,
                WaitSlot {
                    seq: 0,
                    kind: abi::slot_kind::TEARDOWN,
                    word: u64::from(block + abi::d9::LOCK),
                    value: u64::from(block),
                    handle: 0,
                },
            )?;
            Some(tail_to(
                entries()[4],
                tail::wake_word0(D9_SLOT, true, id as u16),
                0,
            ))
        }
        ("IUnknown", "Release") => Some(ret(cw().load(Relaxed))),
        _ => Some(ret(0)),
    }
}

/// Tests: forget every D3D9 mock call.
#[cfg(test)]
pub fn d9_clear() {
    D9_LOG.lock().unwrap().clear();
    D9_PRESENTS.lock().unwrap().clear();
}
