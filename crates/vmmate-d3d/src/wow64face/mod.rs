//! The i686 COM faces of the WOW64-D3D-NATIVE design (workstream W2;
//! docs/designs/d3d-wow64-native.md items 3, 4, 6 and 7). Unless VMMATE_D3D_WOW64_NATIVE=0, a WoW64
//! process's D3D11 and DXGI objects can live in the native provider (libvmmate_d3d_ndll), and what
//! the app holds is a 16-byte [Face32] in a guest slab this DLL reserves. This module is the i686 half:
//! - [render]: the generator. Per method of the W0 table, an export vmm_w64_<Iface>_<Method> with the
//!   hot-patch prologue whose x86 body calls vmm_w64_call(id, entry esp, &result) and returns with the
//!   table's pop; AddRef and Release inline on the face's count word; the 85 vtables, their directory and
//!   the export table; vmm_w64_call, vmm_w64_probe and the wait and AV stubs. The output is
//!   generated.rs (i686 only), kept current by a host test.
//! - the decoders every untrusted guest input goes through ([read_frame], [classify], [tail_record],
//!   [decide], [imports_sharing]), portable so they are tested and fuzzed on x86_64 and i686 alike.
//! - rt (i686): the regions, the probe at device and factory creation, the stub bodies.
//! - [d9]: the Direct3D 9 side's portable parts (D9N §6f S3): the FsBlock seqlock, the live d9
//!   blocks and their users, and the i686-led rows, whose exports call the i686 shims
//!   (rt::shim_body) instead of the private call.
//! - mock (tests, feature w64-mock): an in-process "provider" behind the private call's x86 body, so the
//!   faces run end to end without NDLL.
//!
//! The slab ([abi::slab], contract rev 2): the i686 side writes the guest address of each [VTABLES]
//! row's vtable at slab + VTBL_DIR before the first probe; the provider fills the WaitSlots and owns
//! everything from slab + FACES on.
use abi::methods::{METHODS, VTABLES};
use abi::{Arg, Face32, Handle, Method, Ret, Token, WaitSlot, face_flags, slab, tail};
use vmmate_d3d_w64abi as abi;

pub mod d9;
#[cfg(all(test, windows, target_arch = "x86"))]
mod fs_tests686;
#[cfg(all(windows, target_arch = "x86"))]
mod generated;
#[cfg(all(windows, target_arch = "x86", any(test, feature = "w64-mock")))]
pub(crate) mod mock;
#[cfg(all(windows, target_arch = "x86"))]
pub(crate) mod rt;
#[cfg(test)]
mod tests;
#[cfg(all(test, windows, target_arch = "x86"))]
pub(crate) mod tests686;

pub use abi::switch_on;

/// Fault-safe guest reads: Err carries the first unreadable address (copy_in's contract).
pub trait Guest {
    fn read(&self, addr: u32, out: &mut [u8]) -> Result<(), u32>;
}

/// A byte image placed at a guest base address (tests, fuzz bodies, PE images already in memory).
pub struct Image<'a> {
    pub base: u32,
    pub bytes: &'a [u8],
}

impl Guest for Image<'_> {
    fn read(&self, addr: u32, out: &mut [u8]) -> Result<(), u32> {
        let off = addr.checked_sub(self.base).ok_or(addr)? as usize;
        let end = off.checked_add(out.len()).ok_or(addr)?;
        match self.bytes.get(off..end) {
            Some(b) => {
                out.copy_from_slice(b);
                Ok(())
            }
            None => Err(self.base.saturating_add(self.bytes.len() as u32).max(addr)),
        }
    }
}

pub fn read_u32(g: &impl Guest, addr: u32) -> Result<u32, u32> {
    let mut b = [0u8; 4];
    g.read(addr, &mut b)?;
    Ok(u32::from_le_bytes(b))
}

/// Why a method's stack frame could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameErr {
    /// The id is not a row of the method table.
    Method,
    /// esp + 4 + pop passes 4 GiB.
    Wrap,
    /// The frame is unreadable from this address on.
    Fault(u32),
}

/// One method call as the guest stack holds it at the export's entry: the return address, `this`
/// and the argument slots (stdcall, 4 bytes each, at most 15 with `this`).
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    pub method: &'static Method,
    pub ret: u32,
    pub this: u32,
    pub slots: [u32; 15],
    pub nslots: usize,
}

/// One decoded argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Val {
    U32(u32),
    F32(u32),
    Ptr(u32),
    U64(u64),
    Val8(u64),
}

/// Reads method `id`'s frame at entry esp `esp`.
pub fn read_frame(id: u32, esp: u32, g: &impl Guest) -> Result<Frame, FrameErr> {
    let method = METHODS.get(id as usize).ok_or(FrameErr::Method)?;
    let words = 1 + usize::from(method.pop / 4);
    if words > 16 || method.pop % 4 != 0 || method.pop < 4 {
        return Err(FrameErr::Method);
    }
    let bytes = 4 * words as u32;
    esp.checked_add(bytes - 1).ok_or(FrameErr::Wrap)?;
    let mut buf = [0u8; 64];
    g.read(esp, &mut buf[..bytes as usize])
        .map_err(FrameErr::Fault)?;
    let w =
        |i: usize| u32::from_le_bytes([buf[4 * i], buf[4 * i + 1], buf[4 * i + 2], buf[4 * i + 3]]);
    let mut slots = [0u32; 15];
    for (i, s) in slots.iter_mut().enumerate().take(words - 2) {
        *s = w(i + 2);
    }
    Ok(Frame {
        method,
        ret: w(0),
        this: w(1),
        slots,
        nslots: words - 2,
    })
}

impl Frame {
    /// The arguments after `this`, typed by the method table.
    pub fn args(&self) -> impl Iterator<Item = Val> + '_ {
        let mut at = 0usize;
        self.method.args.iter().map(move |a| {
            let lo = self.slots[at];
            let wide = |hi: u32| u64::from(lo) | u64::from(hi) << 32;
            let v = match a {
                Arg::U32 => Val::U32(lo),
                Arg::F32 => Val::F32(lo),
                Arg::Ptr => Val::Ptr(lo),
                Arg::U64 => Val::U64(wide(self.slots[at + 1])),
                Arg::Val8 => Val::Val8(wide(self.slots[at + 1])),
            };
            at += a.bytes() as usize / 4;
            v
        })
    }
}

/// Where this DLL's vtables and slab are (the directory written at the probe).
#[derive(Clone, Copy, Debug)]
pub struct Dir<'a> {
    pub vtbls: &'a [u32],
    pub slab: u32,
    pub slab_len: u32,
}

/// What an interface pointer the guest handed us is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Obj {
    Null,
    /// One of our faces: in the slab, consistent with the directory, its count word in the slab (its handle is still the provider's
    /// to check against its generation).
    Native {
        face: Face32,
        iface: usize,
    },
    /// Our vtable, but the face around it is inconsistent: E_INVALIDARG.
    Forged,
    /// Someone else's object (an i686 object of today's front, or foreign): its vtable address.
    Other(u32),
}

pub fn classify(ptr: u32, dir: &Dir, g: &impl Guest) -> Result<Obj, u32> {
    if ptr == 0 {
        return Ok(Obj::Null);
    }
    let vtbl = read_u32(g, ptr)?;
    if !dir.vtbls.contains(&vtbl) {
        return Ok(Obj::Other(vtbl));
    }
    let mut b = [0u8; 16];
    g.read(ptr, &mut b)?;
    let w = |i: usize| u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
    let face = Face32 {
        vtbl: w(0),
        count: w(1),
        handle: w(2),
        kind: w(3),
    };
    let iface = (face.kind >> 16) as usize;
    let in_slab = |at: u32, len: u32| {
        at.is_multiple_of(4)
            && at >= dir.slab
            && dir
                .slab
                .checked_add(dir.slab_len)
                .is_some_and(|e| at.checked_add(len).is_some_and(|x| x <= e))
    };
    let count_ok = in_slab(face.count, 4) && in_slab(ptr, 16);
    let ok = dir.vtbls.get(iface) == Some(&vtbl)
        && face.kind & face_flags::NATIVE != 0
        && face.kind & face_flags::DEAD == 0
        && count_ok
        && face.handle != 0;
    Ok(if ok {
        Obj::Native { face, iface }
    } else {
        Obj::Forged
    })
}

/// A decoded tail record (the two TLS words the provider wrote before NDLL_TAIL).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tail {
    Wait {
        method: u16,
        token: Token,
    },
    Av {
        method: u16,
        access: u16,
        addr: u32,
    },
    /// Wake the lock word of WaitSlot slot, then return eax (no retry).
    Wake {
        method: u16,
        slot: u8,
        eax: u32,
    },
}

impl Tail {
    pub fn method(self) -> u16 {
        match self {
            Tail::Wait { method, .. } | Tail::Av { method, .. } | Tail::Wake { method, .. } => {
                method
            }
        }
    }
}

/// Decodes the record; the bool is [tail::VIA_PRIVATE] (the stub runs on vmm_w64_call's frame).
/// Bits 16-23 carry a WAKE record's WaitSlot index ([tail::SLOT_SHIFT]) and are 0 for every other kind.
pub fn tail_record(w0: u32, w1: u32) -> Option<(Tail, bool)> {
    let method = (w0 & 0xffff) as u16;
    let access = ((w0 >> 28) & 3) as u16;
    let via = w0 & tail::VIA_PRIVATE != 0;
    let kind = w0 >> 30;
    let reserved = if kind == tail::WAKE {
        0x0700_0000
    } else {
        0x07ff_0000
    };
    // D9N + DXGI: a private step's id is no method row; it can only come through the private call
    let known = usize::from(method) < METHODS.len()
        || (via && (d9::is_private9(method) || method == abi::DXGI_DISPLAY));
    if w0 & reserved != 0 || !known {
        return None;
    }
    let t = match kind {
        tail::WAIT if access == 0 => Tail::Wait {
            method,
            token: Token(w1),
        },
        tail::AV if access == abi::access::READ || access == abi::access::WRITE => Tail::Av {
            method,
            access,
            addr: w1,
        },
        tail::WAKE if access == 0 => Tail::Wake {
            method,
            slot: (w0 >> tail::SLOT_SHIFT) as u8,
            eax: w1,
        },
        _ => return None,
    };
    Some((t, via))
}

/// Reads WaitSlot index of the slab at slab_at (checked math; None past the slot table). The copy is
/// taken between two reads of seq and kept only when all three agree (a short seqlock; None after four
/// torn reads, which the caller treats as a stale slot).
pub fn wait_slot(g: &impl Guest, slab_at: u32, index: u32) -> Option<WaitSlot> {
    if index >= slab::WAIT_SLOT_COUNT {
        return None;
    }
    let at = slab_at.checked_add(slab::WAIT_SLOTS + 32 * index)?;
    let mut b = [0u8; 32];
    let (mut before, mut after) = ([0u8; 4], [0u8; 4]);
    let acquire = || std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
    let mut stable = false;
    for _ in 0..4 {
        g.read(at, &mut before).ok()?;
        acquire();
        g.read(at, &mut b).ok()?;
        acquire();
        g.read(at, &mut after).ok()?;
        if before == after && before == b[..4] {
            stable = true;
            break;
        }
    }
    if !stable {
        return None;
    }
    let w = |i: usize| u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
    let q = |i: usize| u64::from(w(i)) | u64::from(w(i + 1)) << 32;
    Some(WaitSlot {
        seq: w(0),
        kind: w(1),
        word: q(2),
        value: q(4),
        handle: q(6),
    })
}

/// The mode binding rule (880 V4) before the probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Today's i686 path, no probe.
    I686,
    /// Ask the provider; `must`: a refusal fails the call (the adapter is native).
    Probe { must: bool },
    /// Fail the creation with E_INVALIDARG (a forged face, or a native adapter in a process that
    /// can no longer go native).
    Invalid,
}

/// `adapter`: the classified pAdapter (Null for factories); `sharing`: the process loaded or imports
/// a shared-resource DLL, so native mode is refused for good.
pub fn decide(switch: bool, sharing: bool, adapter: Obj) -> Decision {
    match adapter {
        _ if !switch => Decision::I686,
        Obj::Forged => Decision::Invalid,
        Obj::Other(_) => Decision::I686,
        Obj::Native { .. } if sharing => Decision::Invalid,
        Obj::Native { .. } => Decision::Probe { must: true },
        Obj::Null if sharing => Decision::I686,
        Obj::Null => Decision::Probe { must: false },
    }
}

/// The DLLs whose presence refuses native mode for the whole process (shared resources stay i686).
pub const SHARING_DLLS: [&str; 4] = ["d3d10_1.dll", "d2d1.dll", "dcomp.dll", "d3d11on12.dll"];

/// Whether the PE image at `base` imports (directly or delay-loaded) one of [SHARING_DLLS].
/// Bounded: at most 1024 descriptors per table, names up to 256 bytes; any unreadable or malformed
/// part reads as "no import there".
pub fn imports_sharing(g: &impl Guest, base: u32) -> bool {
    let at = |off: u32| base.checked_add(off);
    let Some(lfanew) = at(0x3c).and_then(|a| read_u32(g, a).ok()) else {
        return false;
    };
    let Some(nt) = at(lfanew) else { return false };
    if read_u32(g, nt) != Ok(0x4550) {
        return false;
    }
    let opt = nt.wrapping_add(24);
    let mut magic = [0u8; 2];
    if nt.checked_add(24 + 96 + 16 * 14).is_none() || g.read(opt, &mut magic).is_err() {
        return false;
    }
    let dirs = match u16::from_le_bytes(magic) {
        0x10b => opt + 96,
        0x20b => opt + 112,
        _ => return false,
    };
    let dir = |i: u32| read_u32(g, dirs + 8 * i).ok().filter(|&r| r != 0);
    let named = |rva: u32| -> bool {
        let Some(a) = at(rva) else { return false };
        let mut name = [0u8; 256];
        let mut n = 0;
        while n < name.len() {
            let mut c = [0u8; 1];
            if a.checked_add(n as u32)
                .is_none_or(|p| g.read(p, &mut c).is_err())
                || c[0] == 0
            {
                break;
            }
            name[n] = c[0].to_ascii_lowercase();
            n += 1;
        }
        SHARING_DLLS.iter().any(|d| d.as_bytes() == &name[..n])
    };
    let scan = |table: u32, size: u32, name_at: u32, va_flag: bool| -> bool {
        for k in 0..1024u32 {
            let Some(d) = at(table).and_then(|t| t.checked_add(k * size)) else {
                return false;
            };
            let (Ok(first), Ok(name)) = (read_u32(g, d), read_u32(g, d.wrapping_add(name_at)))
            else {
                return false;
            };
            if first == 0 && name == 0 {
                return false;
            }
            let rva = if va_flag && first & 1 == 0 {
                name.wrapping_sub(base)
            } else {
                name
            };
            if named(rva) {
                return true;
            }
        }
        false
    };
    dir(1).is_some_and(|t| scan(t, 20, 12, false)) || dir(13).is_some_and(|t| scan(t, 32, 4, true))
}

/// The decoders' fuzz body: the seeded sweep in tests.rs (host, and i686 under wine32 in d3d_wine)
/// and fuzz/fuzz_targets/w64face.rs run it. Panics on a broken invariant; overflow checks catch a wrap.
pub fn fuzz_one(data: &[u8]) {
    if data.len() < 12 {
        return;
    }
    let w = |i: usize| u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
    let (base, a, b) = (w(0), w(4), w(8));
    let img = Image {
        base,
        bytes: &data[12..],
    };
    if let Ok(f) = read_frame(a % (METHODS.len() as u32 + 2), b, &img) {
        assert!(f.nslots <= 15);
        let n: u32 = f.method.args.iter().map(|x| x.bytes()).sum();
        assert_eq!(4 * f.nslots as u32, n);
        assert_eq!(f.args().count(), f.method.args.len());
    }
    let vt = [w(4), w(8)];
    let dir = Dir {
        vtbls: &vt,
        slab: a,
        slab_len: b,
    };
    if let Ok(Obj::Native { face, iface }) = classify(base.wrapping_add(b % 64), &dir, &img) {
        assert!(iface < vt.len() && face.count % 4 == 0 && face.handle != 0);
    }
    if let Some((t, via)) = tail_record(a, b) {
        assert!(
            usize::from(t.method()) < METHODS.len()
                || via && (d9::is_private9(t.method()) || t.method() == abi::DXGI_DISPLAY)
        );
    }
    if wait_slot(&img, base, a % 300).is_some() {
        assert!(a % 300 < slab::WAIT_SLOT_COUNT);
    }
    let _ = imports_sharing(&img, base);
    let _ = imports_sharing(&img, base.wrapping_add(a % 4096));
}

/// The guest address range [addr, addr + len) as checked u32 math (None when it passes 4 GiB).
pub fn range(addr: u32, len: u32) -> Option<(u32, u32)> {
    addr.checked_add(len).map(|end| (addr, end))
}

/// The value an unbound private call answers once the provider stopped serving (the landed case):
/// DXGI_ERROR_DEVICE_REMOVED for HRESULT methods, 0 otherwise.
pub fn removed_value(m: &Method) -> u32 {
    match m.ret {
        Ret::Hresult => 0x887a_0005,
        _ => 0,
    }
}

/// The handle a face names (for logs and the mock).
pub fn handle_of(face: &Face32) -> Handle {
    Handle(face.handle)
}

/// The export name of a method (vmm_w64_<Iface>_<Method>).
pub fn export_name(m: &Method) -> String {
    let mut b = [0u8; 128];
    let n = m.export(&mut b);
    String::from_utf8_lossy(&b[..n.min(b.len())]).into_owned()
}

fn vt_label(iface: &str) -> String {
    format!("_vmm_w64_vt_{iface}")
}

/// The generated.rs source: one global_asm! with every export, vtable and stub.
pub fn render() -> String {
    let mut a: Vec<String> = Vec::new();
    let mut l = |s: String| a.push(s);
    let pro = ".byte 0x8b, 0xff, 0x55, 0x8b, 0xec, 0x5d";
    l(".section .text$vmmw64,\"xr\"".into());
    l(".p2align 4".into());
    for m in METHODS {
        let name = export_name(m);
        l(format!(".globl _{name}"));
        l(".p2align 4".into());
        l(format!("_{name}:"));
        l(pro.into());
        match (m.iface, m.name) {
            ("IUnknown", "AddRef") => {
                for s in [
                    "mov ecx, [esp+4]",
                    "mov ecx, [ecx+4]",
                    "mov eax, 1",
                    "lock xadd [ecx], eax",
                    "inc eax",
                    "ret 4",
                ] {
                    l(s.into());
                }
            }
            ("IUnknown", "Release") => {
                for s in [
                    "mov ecx, [esp+4]",
                    "mov ecx, [ecx+4]",
                    "mov eax, [ecx]",
                    ".Lw64_release_loop:",
                    "test eax, eax",
                    "jz .Lw64_release_none",
                    "lea edx, [eax-1]",
                    "lock cmpxchg [ecx], edx",
                    "jnz .Lw64_release_loop",
                    "test edx, edx",
                    "jz .Lw64_release_cross",
                    "mov eax, edx",
                    "ret 4",
                    ".Lw64_release_none:",
                    "ret 4",
                    ".Lw64_release_cross:",
                ] {
                    l(s.into());
                }
                fallback(&mut l, m);
            }
            _ if d9::is_shim_row(m) => shim(&mut l, m),
            _ => fallback(&mut l, m),
        }
    }
    // D9N (d9::CROSS_AT): the D3D9 device faces' Release crosses at or below the cross-at word
    l(format!(".globl _{}", abi::d9::DEVICE_RELEASE));
    l(".p2align 4".into());
    l(format!("_{}:", abi::d9::DEVICE_RELEASE));
    l(pro.into());
    for s in [
        "mov ecx, [esp+4]",
        "mov ecx, [ecx+4]",
        "mov eax, [ecx]",
        ".Lw64_d9_release_loop:",
        "test eax, eax",
        "jz .Lw64_d9_release_none",
        "lea edx, [eax-1]",
        "lock cmpxchg [ecx], edx",
        "jnz .Lw64_d9_release_loop",
        &format!("cmp edx, [ecx+{}]", abi::d9::CROSS_AT),
        "jbe .Lw64_d9_release_cross",
        "mov eax, edx",
        "ret 4",
        ".Lw64_d9_release_none:",
        "ret 4",
        ".Lw64_d9_release_cross:",
    ] {
        l(s.into());
    }
    fallback(&mut l, &METHODS[2]);
    // Rev 2.13: IDXGISwapChain..4 faces' Release runs inline above 1 and hands count 0 to the
    // i686 fullscreen teardown body so a swap chain released while fullscreen restores window/mode.
    l(format!(".globl _{}", abi::SWAPCHAIN_RELEASE));
    l(".p2align 4".into());
    l(format!("_{}:", abi::SWAPCHAIN_RELEASE));
    l(pro.into());
    for s in [
        "mov ecx, [esp+4]",
        "mov ecx, [ecx+4]",
        "mov eax, [ecx]",
        ".Lw64_sc_release_loop:",
        "test eax, eax",
        "jz .Lw64_sc_release_none",
        "lea edx, [eax-1]",
        "lock cmpxchg [ecx], edx",
        "jnz .Lw64_sc_release_loop",
        "test edx, edx",
        "jz .Lw64_sc_release_cross",
        "mov eax, edx",
        "ret 4",
        ".Lw64_sc_release_none:",
        "ret 4",
        ".Lw64_sc_release_cross:",
        "mov eax, esp",
        "push eax",
        "call {sc_release_body}",
        "add esp, 4",
        "ret 4",
    ] {
        l(s.into());
    }
    let stub = |l: &mut dyn FnMut(String), name: &str, body: &[&str]| {
        l(format!(".globl _{name}"));
        l(".p2align 4".into());
        l(format!("_{name}:"));
        for s in body {
            l((*s).into());
        }
    };
    stub(
        &mut l,
        abi::PRIVATE_CALL,
        &[
            pro,
            "mov eax, esp",
            "push eax",
            "call {call_body}",
            "add esp, 4",
            "test edx, edx",
            "jnz .Lw64_call_tail",
            "ret 12",
            ".Lw64_call_tail:",
            "jmp edx",
        ],
    );
    stub(
        &mut l,
        abi::PROBE,
        &[
            pro,
            "mov eax, esp",
            "push eax",
            "call {probe_body}",
            "add esp, 4",
            "ret 4",
        ],
    );
    let tail_stub = [
        "mov eax, esp",
        "push eax",
        "call {tail_body}",
        "add esp, 4",
        "pop ecx",
        "add esp, edx",
        "jmp ecx",
    ];
    stub(&mut l, abi::WAIT_STUB, &tail_stub);
    stub(&mut l, abi::AV_STUB, &tail_stub);
    stub(&mut l, abi::WAKE_STUB, &tail_stub);
    stub(
        &mut l,
        "vmm_w64_reissue",
        &[
            "push dword ptr [esp+12]",
            "push dword ptr [esp+12]",
            "push dword ptr [esp+12]",
            &format!("call _{}", abi::PRIVATE_CALL),
            ".globl _vmm_w64_reissue_ret",
            "_vmm_w64_reissue_ret:",
            "ret",
        ],
    );
    l(".section .rdata$vmmw64,\"dr\"".into());
    l(".p2align 2".into());
    for (iface, ids) in VTABLES {
        l(format!("{}:", vt_label(iface)));
        let device9 = matches!(*iface, "IDirect3DDevice9" | "IDirect3DDevice9Ex");
        let swapchain = matches!(
            *iface,
            "IDXGISwapChain"
                | "IDXGISwapChain1"
                | "IDXGISwapChain2"
                | "IDXGISwapChain3"
                | "IDXGISwapChain4"
        );
        let row: Vec<String> = ids
            .iter()
            .map(|&id| match id {
                2 if device9 => format!("_{}", abi::d9::DEVICE_RELEASE),
                2 if swapchain => format!("_{}", abi::SWAPCHAIN_RELEASE),
                _ => format!("_{}", export_name(&METHODS[id as usize])),
            })
            .collect();
        for chunk in row.chunks(8) {
            l(format!(".long {}", chunk.join(", ")));
        }
    }
    l(".globl _vmm_w64_vtbl_dir".into());
    l("_vmm_w64_vtbl_dir:".into());
    for (iface, _) in VTABLES {
        l(format!(".long {}", vt_label(iface)));
    }
    l(".globl _vmm_w64_exports".into());
    l("_vmm_w64_exports:".into());
    for m in METHODS {
        l(format!(".long _{}", export_name(m)));
    }
    l(".globl _vmm_w64_entries".into());
    l("_vmm_w64_entries:".into());
    for e in [
        abi::PRIVATE_CALL,
        abi::PROBE,
        abi::WAIT_STUB,
        abi::AV_STUB,
        abi::WAKE_STUB,
        "vmm_w64_reissue",
        "vmm_w64_reissue_ret",
    ] {
        l(format!(".long _{e}"));
    }
    l(".section .drectve,\"yn\"".into());
    for m in METHODS {
        l(format!(".ascii \" -export:{}\"", export_name(m)));
    }
    for e in [
        abi::PRIVATE_CALL,
        abi::PROBE,
        abi::WAIT_STUB,
        abi::AV_STUB,
        abi::WAKE_STUB,
    ] {
        l(format!(".ascii \" -export:{e}\""));
    }
    l(".text".into());
    let mut out = String::from(
        "// @generated by wow64face::render from vmmate-d3d-w64abi's method table; do not edit.\n\
         // Regenerate: VMMATE_REGEN=1 cargo test -p vmmate-d3d --lib wow64face::tests::generated_is_current\n\
         core::arch::global_asm!(\n",
    );
    for s in &a {
        out.push_str(&format!("    {s:?},\n"));
    }
    out.push_str(
        "    call_body = sym super::rt::call_body,\n    probe_body = sym super::rt::probe_body,\n    \
         tail_body = sym super::rt::tail_body,\n    shim_body = sym super::rt::shim_body,\n    \
         sc_release_body = sym super::rt::swapchain_release_body,\n);\n",
    );
    out
}

/// D9N §6f S3: the x86 body of a Class::Shim or Class::I686Only row: shim_body(id, entry esp)
/// runs the i686 shim (which reaches the provider, if at all, through vmm_w64_call's private steps),
/// then the method's pop. Every such row returns in eax ([d9] tests it).
fn shim(l: &mut impl FnMut(String), m: &Method) {
    l("mov eax, esp".into());
    l("push eax".into());
    l(format!("push {}", m.id));
    l("call {shim_body}".into());
    l("add esp, 8".into());
    l(format!("ret {}", m.pop));
}

/// The x86 body every non-inline export shares: vmm_w64_call(id, entry esp, &result), then the
/// method's result convention and pop.
fn fallback(l: &mut impl FnMut(String), m: &Method) {
    l("mov eax, esp".into());
    l("sub esp, 8".into());
    l("push esp".into());
    l("push eax".into());
    l(format!("push {}", m.id));
    l(format!("call _{}", abi::PRIVATE_CALL));
    match m.ret {
        Ret::U64 => {
            l("mov eax, [esp]".into());
            l("mov edx, [esp+4]".into());
        }
        Ret::F32 => l("fld dword ptr [esp]".into()),
        _ => {}
    }
    l("add esp, 8".into());
    l(format!("ret {}", m.pop));
}
