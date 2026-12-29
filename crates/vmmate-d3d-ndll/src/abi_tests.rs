use super::*;
use crate::exec::Drain;
use crate::guest::Arena;
use crate::table::Kind;

const SLAB: u32 = 0x10_0000;
const SLAB_LEN: u32 = 0x2_0000;
const REQ: u32 = 0x13_0000;
const ARGS: u32 = 0x13_0100;
const LEVELS: u32 = 0x13_0200;
const PPDEV: u32 = 0x13_0300;
const PLEVEL: u32 = 0x13_0304;
const PPCTX: u32 = 0x13_0308;
const RIID: u32 = 0x13_0400;
const OUT: u32 = 0x13_0500;
const STACK: u32 = 0x13_0600;
const DYNPOOL: u32 = 0x13_8000;
const READBACK: u32 = 0x13_9000;
const BOUND: u32 = 0x5000_0000;
const AUX: [u64; 2] = [0x6000_0000, 0x6000_0010];

fn words(g: &Arena, at: u32, w: &[u32]) {
    let b: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    g.poke(at, &b);
}

struct P {
    t: &'static Table,
    g: Arena,
    p: Process,
}

impl P {
    fn new() -> P {
        P::with_arena(0x4_0000)
    }

    fn with_arena(len: usize) -> P {
        let g = Arena::new(0x10_0000, len);
        let dir: Vec<u32> = (0..VTABLES.len() as u32)
            .map(|i| 0x7000_0000 + 4 * i)
            .collect();
        words(&g, SLAB, &dir);
        words(&g, LEVELS, &[0xb000]);
        P {
            t: Box::leak(Box::new(Table::with_quarantine(0))),
            g,
            p: Process::new(),
        }
    }

    fn req(&self, kind: u32, slab: u32) {
        let mut w = [0u32; 21];
        w[..8].copy_from_slice(&[
            abi::CONTRACT,
            kind,
            slab,
            SLAB_LEN,
            DYNPOOL,
            0x1000,
            READBACK,
            0x1000,
        ]);
        w[8] = ARGS;
        w[16] = 1;
        w[17] = 2;
        w[18] = BOUND;
        words(&self.g, REQ, &w);
    }

    fn device_args(&self, flags: u32, pp_device: u32) {
        words(
            &self.g,
            ARGS,
            &[0, 1, 0, flags, LEVELS, 1, 7, pp_device, PLEVEL, PPCTX],
        );
    }

    fn probe(&self, switch: bool) -> u32 {
        probe(
            self.t,
            &self.g,
            &self.p,
            Some(&Drain),
            REQ,
            AUX,
            &|a| a == BOUND,
            switch,
        )
    }

    fn mode(&self) -> (u32, u32) {
        (self.g.peek_u32(REQ + 76), self.g.peek_u32(REQ + 80))
    }

    fn count(&self, face: u32) -> u32 {
        self.g.peek_u32(self.g.peek_u32(face + 4))
    }
}

#[test]
fn the_switch_off_keeps_the_i686_front() {
    let p = P::new();
    p.req(probe_kind::DEVICE, SLAB);
    p.device_args(0, PPDEV);
    assert_eq!(p.probe(false), hr::S_OK);
    assert_eq!(p.mode(), (probe_mode::I686, refusal::SWITCH_OFF));
    assert_eq!(p.g.peek_u32(PPDEV), 0);
}

#[test]
fn a_native_probe_creates_the_device_and_writes_its_outs() {
    let p = P::new();
    p.req(probe_kind::DEVICE, SLAB);
    p.device_args(0, PPDEV);
    assert_eq!(p.probe(true), hr::S_OK);
    assert_eq!(p.mode(), (probe_mode::NATIVE, refusal::NONE));
    assert_eq!(p.g.peek_u32(PLEVEL), 0xb000);
    let dev = p.g.peek_u32(PPDEV);
    assert_eq!(
        p.t.resolve(&p.g, dev).map(|(_, k)| k.kind),
        Some(Kind::Device)
    );
    let ctx = p.g.peek_u32(PPCTX);
    assert_eq!(
        p.t.resolve(&p.g, ctx).map(|(_, k)| k.kind),
        Some(Kind::Context)
    );
}

#[test]
fn a_device_probe_with_a_native_adapter_holds_that_adapter() {
    let p = P::new();
    p.req(probe_kind::FACTORY, SLAB);
    let iid = crate::iids::IIDS
        .iter()
        .find(|(n, _)| *n == "IDXGIFactory1")
        .unwrap()
        .1;
    p.g.poke(RIID, &crate::dxgi::guid_bytes(iid));
    words(&p.g, ARGS, &[RIID, OUT]);
    assert_eq!(p.probe(true), hr::S_OK);
    let f = p.g.peek_u32(OUT);
    let (fh, _) = p.t.resolve(&p.g, f).unwrap();
    assert_eq!(
        crate::dxgi::enum_adapters(p.t, &p.g, fh, 0, OUT + 4),
        Ok(hr::S_OK)
    );
    let a = p.g.peek_u32(OUT + 4);
    assert_eq!(p.count(a), 1);
    p.req(probe_kind::DEVICE, SLAB);
    words(&p.g, ARGS, &[a, 0, 0, 0, LEVELS, 1, 7, PPDEV, PLEVEL, 0]);
    assert_eq!(p.probe(true), hr::S_OK);
    assert_eq!(p.mode(), (probe_mode::NATIVE, refusal::NONE));
    assert_eq!(p.count(a), 2, "the probe's device holds the native adapter");
    let (dev, _) = p.t.resolve(&p.g, p.g.peek_u32(PPDEV)).unwrap();
    assert_eq!(
        crate::dxgi::device_get_adapter(p.t, &p.g, dev, OUT + 8),
        Ok(hr::S_OK)
    );
    assert_eq!(p.g.peek_u32(OUT + 8), a);
    assert_eq!(p.count(a), 3);
}

#[test]
fn a_null_device_out_validates_only() {
    let p = P::new();
    p.req(probe_kind::DEVICE, SLAB);
    p.device_args(0, 0);
    assert_eq!(p.probe(true), hr::S_FALSE);
    assert_eq!(p.g.peek_u32(PLEVEL), 0xb000);
    assert_eq!(p.t.live(), 0);
}

#[test]
fn uncovered_and_unbound_creations_stay_i686() {
    let p = P::new();
    p.req(probe_kind::DEVICE, SLAB);
    p.device_args(0x2, PPDEV);
    assert_eq!(p.probe(true), hr::S_OK);
    assert_eq!(p.mode(), (probe_mode::I686, refusal::UNCOVERED));
    p.device_args(0, PPDEV);
    let mut w = p.g.peek(REQ, 84);
    w[72..76].copy_from_slice(&0u32.to_le_bytes());
    p.g.poke(REQ, &w);
    assert_eq!(p.probe(true), hr::S_OK);
    assert_eq!(p.mode(), (probe_mode::I686, refusal::NOT_BOUND));
    assert_eq!(p.t.live(), 0);
}

#[test]
fn debug_and_video_flags_are_accepted_with_native_adapter_and_refused_with_null() {
    let p = P::new();
    // NULL adapter: DEBUG (0x2), VIDEO_SUPPORT (0x800) and both stay I686.
    for flags in [0x2, 0x800, 0x802] {
        p.req(probe_kind::DEVICE, SLAB);
        p.device_args(flags, PPDEV);
        assert_eq!(p.probe(true), hr::S_OK, "null adapter flags {flags:#x}");
        assert_eq!(
            p.mode(),
            (probe_mode::I686, refusal::UNCOVERED),
            "null adapter flags {flags:#x}"
        );
    }
    assert_eq!(p.t.live(), 0);

    // Native adapter: DEBUG, VIDEO_SUPPORT and both succeed natively and preserve flags.
    p.req(probe_kind::FACTORY, SLAB);
    let iid = crate::iids::IIDS
        .iter()
        .find(|(n, _)| *n == "IDXGIFactory1")
        .unwrap()
        .1;
    p.g.poke(RIID, &crate::dxgi::guid_bytes(iid));
    words(&p.g, ARGS, &[RIID, OUT]);
    assert_eq!(p.probe(true), hr::S_OK);
    let f = p.g.peek_u32(OUT);
    let (fh, _) = p.t.resolve(&p.g, f).unwrap();
    assert_eq!(
        crate::dxgi::enum_adapters(p.t, &p.g, fh, 0, OUT + 4),
        Ok(hr::S_OK)
    );
    let a = p.g.peek_u32(OUT + 4);

    for flags in [0x2, 0x800, 0x802] {
        p.req(probe_kind::DEVICE, SLAB);
        words(
            &p.g,
            ARGS,
            &[a, 0, 0, flags, LEVELS, 1, 7, PPDEV, PLEVEL, 0],
        );
        assert_eq!(p.probe(true), hr::S_OK, "native adapter flags {flags:#x}");
        assert_eq!(
            p.mode(),
            (probe_mode::NATIVE, refusal::NONE),
            "native adapter flags {flags:#x}"
        );
        let (dev, peek) = p.t.resolve(&p.g, p.g.peek_u32(PPDEV)).unwrap();
        assert_eq!(peek.kind, Kind::Device);
        assert_eq!(
            crate::devquery::get_creation_flags(p.t, dev),
            Ok(flags),
            "GetCreationFlags returns app flags {flags:#x}"
        );
    }

    // Native adapter still refuses HARDWARE driver type and unsupported feature level.
    p.req(probe_kind::DEVICE, SLAB);
    words(&p.g, ARGS, &[a, 1, 0, 0, LEVELS, 1, 7, PPDEV, PLEVEL, 0]);
    assert_eq!(p.probe(true), hr::S_OK);
    assert_eq!(p.mode(), (probe_mode::I686, refusal::UNCOVERED));

    words(&p.g, LEVELS + 16, &[crate::device::level::L11_1]);
    p.req(probe_kind::DEVICE, SLAB);
    words(
        &p.g,
        ARGS,
        &[a, 0, 0, 0, LEVELS + 16, 1, 7, PPDEV, PLEVEL, 0],
    );
    assert_eq!(p.probe(true), hr::S_OK);
    assert_eq!(p.mode(), (probe_mode::I686, refusal::UNCOVERED));
}

#[test]
fn one_slab_per_process() {
    let p = P::new();
    p.req(probe_kind::DEVICE, SLAB);
    p.device_args(0, PPDEV);
    assert_eq!(p.probe(true), hr::S_OK);
    p.req(probe_kind::DEVICE, SLAB + 0x1000);
    assert_eq!(p.probe(true), hr::S_OK);
    assert_eq!(p.mode(), (probe_mode::I686, refusal::CONTRACT));
}

#[test]
fn a_native_factory_answers_its_riid_with_one_reference() {
    let p = P::new();
    p.req(probe_kind::FACTORY, SLAB);
    let iid = crate::iids::IIDS
        .iter()
        .find(|(n, _)| *n == "IDXGIFactory1")
        .unwrap()
        .1;
    p.g.poke(RIID, &crate::dxgi::guid_bytes(iid));
    words(&p.g, ARGS, &[RIID, OUT]);
    assert_eq!(p.probe(true), hr::S_OK);
    assert_eq!(p.mode(), (probe_mode::NATIVE, refusal::NONE));
    let f = p.g.peek_u32(OUT);
    assert_eq!(
        p.t.resolve(&p.g, f).map(|(_, k)| k.kind),
        Some(Kind::Factory)
    );
    assert_eq!(p.count(f), 1);
}

#[test]
fn the_export_rows_name_every_exported_method_and_the_two_entries() {
    let rows = exports();
    let n = METHODS.iter().filter(|m| m.exported()).count();
    assert_eq!(rows.len(), n + 2);
    // SAFETY: every row points at NUL-terminated strings that live for the process.
    let s = |p: *const c_char| unsafe { std::ffi::CStr::from_ptr(p) }.to_str().unwrap();
    for r in &rows[..n] {
        assert!(s(r.name).starts_with("vmm_w64_"), "{}", s(r.name));
        assert_eq!(s(r.aux[0]), "vmm_w64_wake");
        assert_eq!(s(r.module), "vmmate_d3d.dll");
    }
    assert_eq!(s(rows[n].name), "vmm_w64_probe");
    assert_eq!(
        (s(rows[n].aux[0]), s(rows[n].aux[1])),
        ("vmm_w64_wait", "vmm_w64_av")
    );
    assert_eq!(s(rows[n + 1].name), "vmm_w64_call");
    assert!(
        rows.iter().all(|r| !matches!(
            s(r.name),
            "vmm_w64_IDirect3DDevice9_Present" | "vmm_w64_IDirect3DDevice9_TestCooperativeLevel"
        )),
        "a D3D9 shim row is bound by name, so xtajit would skip its i686 shim"
    );
    assert_eq!(std::mem::size_of::<NdllExport>(), 40);
}

#[test]
fn the_private_call_runs_the_method_and_pops_12() {
    let p = P::new();
    p.req(probe_kind::DEVICE, SLAB);
    p.device_args(0, PPDEV);
    assert_eq!(p.probe(true), hr::S_OK);
    let dev = p.g.peek_u32(PPDEV);
    let id = METHODS
        .iter()
        .position(|m| m.iface == "ID3D11Device" && m.name == "GetFeatureLevel")
        .unwrap();
    words(&p.g, STACK, &[0xdead_beef, dev]);
    let mut call = NdllCallV2 {
        args: [id as u64, u64::from(STACK), 0, 0],
        ..Default::default()
    };
    let fresh = Process::new();
    let rc = entry(
        p.t,
        &p.g,
        &fresh,
        Some(&Drain),
        PRIVATE_ID,
        &mut call,
        &|_| true,
        true,
        dispatch::handler_for::<Arena>,
    );
    assert_eq!(rc, ret_code::RETURN);
    assert_eq!((call.eax, call.pop), (0xb000, 12));
}

#[test]
fn after_a_landed_call_everything_answers_device_removed() {
    let id = METHODS
        .iter()
        .position(|m| m.iface == "ID3D11Device" && m.name == "CreateBuffer")
        .unwrap();
    let mut call = NdllCallV2 {
        args: [id as u64, 0, 0, 0],
        ..Default::default()
    };
    assert_eq!(landed(PRIVATE_ID, &mut call), ret_code::RETURN);
    assert_eq!((call.eax, call.pop), (hr::DXGI_ERROR_DEVICE_REMOVED, 12));
    assert_eq!(landed(id as u32, &mut call), ret_code::RETURN);
    assert_eq!(call.pop, u32::from(METHODS[id].pop));
}

#[test]
fn a_thread_without_tls_expansion_slots_declines_before_anything() {
    let p = P::new();
    p.req(probe_kind::DEVICE, SLAB);
    let mut w = p.g.peek(REQ, 84);
    w[64..68].copy_from_slice(&70u32.to_le_bytes());
    p.g.poke(REQ, &w);
    p.device_args(0, PPDEV);
    assert_eq!(p.probe(true), hr::S_OK);
    assert_eq!(p.mode(), (probe_mode::NATIVE, refusal::NONE));
    let dev = p.g.peek_u32(PPDEV);
    let id = METHODS
        .iter()
        .position(|m| m.iface == "ID3D11Device" && m.name == "GetFeatureLevel")
        .unwrap();
    words(&p.g, STACK, &[0xdead_beef, dev]);
    let teb = STACK + 0x100;
    let mut call = NdllCallV2 {
        teb32: u64::from(teb),
        esp: u64::from(STACK),
        ..Default::default()
    };
    let run = |call: &mut NdllCallV2| {
        method(
            p.t,
            &p.g,
            &p.p,
            id as u16,
            call,
            false,
            dispatch::handler_for(id as u16),
        )
    };
    assert_eq!(run(&mut call), ret_code::DECLINE);
    words(&p.g, teb + 0xf94, &[STACK + 0x800]);
    assert_eq!(run(&mut call), ret_code::RETURN);
    assert_eq!(call.eax, 0xb000);
}

mod bound {
    use super::*;
    use crate::exec::{Fns, MacLib};
    use std::sync::atomic::{AtomicU64, Ordering};

    static DETACHED: AtomicU64 = AtomicU64::new(0);
    unsafe extern "C" fn kick(_h: u64) {}
    unsafe extern "C" fn wait(_h: u64, v: u64, _ms: u32) -> u64 {
        v
    }
    unsafe extern "C" fn detach(h: u64) {
        DETACHED.fetch_add(h, Ordering::Relaxed);
    }
    const RING: u32 = 0x14_0000;
    const HEAP: u32 = 0x16_0000;

    fn setup(handle: u64) -> (P, MacLib) {
        let p = P::with_arena(0x8_0000);
        let ring_len = vmmate_gpucmd::ring::ring_bytes(1 << 16) as u32;
        // SAFETY: arena words, nobody attached.
        unsafe { vmmate_gpucmd::ring::init(p.g.host(RING) as *mut u8, ring_len as usize).unwrap() };
        p.req(probe_kind::DEVICE, SLAB);
        words(
            &p.g,
            REQ + 84,
            &[
                RING,
                ring_len,
                HEAP,
                0x1_0000,
                handle as u32,
                0,
                abi::gpu_flags::ASYNC,
            ],
        );
        let lib = MacLib(Fns {
            kick,
            kick_async: kick,
            wait,
            detach,
        });
        (p, lib)
    }

    fn probe(p: &P, lib: &MacLib) -> u32 {
        super::probe(p.t, &p.g, &p.p, Some(lib), REQ, AUX, &|a| a == BOUND, true)
    }

    /// The attachment moves to the provider at the copy_out of gpu_owned = 1,
    /// and only for a device that is created.
    #[test]
    fn a_created_device_owns_the_attachment_and_validation_takes_none() {
        let (p, lib) = setup(9);
        p.device_args(0, 0);
        assert_eq!(probe(&p, &lib), hr::S_FALSE);
        assert_eq!(p.mode(), (probe_mode::NATIVE, refusal::NONE));
        assert_eq!(
            p.g.peek_u32(REQ + abi::probe_out::GPU_OWNED),
            0,
            "validate-only"
        );
        p.device_args(0, PPDEV);
        assert_eq!(probe(&p, &lib), hr::S_OK);
        assert_eq!(p.g.peek_u32(REQ + abi::probe_out::GPU_OWNED), 1);
        assert_ne!(p.g.peek_u32(PPDEV), 0);
        assert_eq!(
            DETACHED.load(Ordering::Relaxed),
            0,
            "a live device keeps it"
        );
        let (dev, _) = p.t.resolve(&p.g, p.g.peek_u32(PPDEV)).unwrap();
        let mut guard = crate::device::lock_of(p.t, dev).unwrap().unwrap();
        let (st, _) = crate::device::parts(&mut guard).unwrap();
        assert!(
            st.gpu.is_some(),
            "880 row 199 M4: stored while the device was built"
        );
    }

    #[test]
    fn a_device_probe_without_an_executor_handle_stays_i686() {
        let (p, lib) = setup(0);
        p.device_args(0, PPDEV);
        assert_eq!(probe(&p, &lib), hr::S_OK);
        assert_eq!(p.mode(), (probe_mode::I686, refusal::UNCOVERED));
        assert_eq!(p.g.peek_u32(REQ + abi::probe_out::GPU_OWNED), 0);
        assert_eq!(p.g.peek_u32(PPDEV), 0);
    }

    #[test]
    fn an_older_contract_is_refused_before_the_grown_record_is_read() {
        let (p, lib) = setup(9);
        words(&p.g, REQ, &[abi::CONTRACT - 1]);
        p.device_args(0, PPDEV);
        assert_eq!(probe(&p, &lib), hr::S_OK);
        assert_eq!(p.mode(), (probe_mode::I686, refusal::CONTRACT));
    }
}

#[test]
fn a_u64_or_f32_method_through_the_private_call_fills_its_result_buffer() {
    let p = P::new();
    p.req(probe_kind::DEVICE, SLAB);
    p.device_args(0, PPDEV);
    assert_eq!(p.probe(true), hr::S_OK);
    let ctx = p.g.peek_u32(PPCTX);
    for name in ["GetResourceMinLOD", "GetCompletedValue"] {
        let id = METHODS.iter().position(|m| m.name == name).unwrap();
        words(&p.g, STACK, &[0xdead_beef, ctx, 0]);
        words(&p.g, OUT, &[0xffff_ffff, 0xffff_ffff]);
        let mut call = NdllCallV2 {
            args: [id as u64, u64::from(STACK), u64::from(OUT), 0],
            ..Default::default()
        };
        let fresh = Process::new();
        let rc = entry(
            p.t,
            &p.g,
            &fresh,
            Some(&Drain),
            PRIVATE_ID,
            &mut call,
            &|_| true,
            true,
            dispatch::handler_for::<Arena>,
        );
        assert_eq!(rc, ret_code::RETURN, "{name}");
        assert_eq!(call.pop, 12);
        assert_eq!(
            p.g.peek(OUT, 8),
            u64::from(call.eax).to_le_bytes(),
            "{name}: both words written"
        );
    }
}

/// The private call's U64 answer has no high word yet (handlers return u32),
/// so no fence may exist natively: CreateFence stays unserved (E_NOTIMPL) until it gets one.
#[test]
fn create_fence_stays_unserved_until_u64_answers_carry_a_high_word() {
    let id = METHODS
        .iter()
        .position(|m| m.name == "CreateFence")
        .unwrap() as u16;
    assert!(dispatch::handler_for::<Arena>(id).is_none());
    assert!(
        !METHODS
            .iter()
            .enumerate()
            .any(|(i, m)| m.ret == Ret::U64 && dispatch::handler_for::<Arena>(i as u16).is_some())
    );
}

// ---------------------------------------------------------------- D9N §6f S1: the D3D9 probe

const D9_BLOCK: u32 = 0x14_0000;
const D9_PP: u32 = 0x13_0700;

/// A kind-5 probe: device type, behaviour flags, the d9 block's length and the present
/// parameters; the device face goes to PPDEV.
fn d9_probe(p: &P, devtype: u32, flags: u32, block_len: u32, pp: [u32; 14], switch: bool) -> u32 {
    p.req(probe_kind::D3D9_DEVICE, SLAB);
    words(&p.g, REQ + 24, &[D9_BLOCK, block_len]);
    words(&p.g, D9_PP, &pp);
    words(&p.g, PPDEV, &[0xffff_ffff]);
    words(
        &p.g,
        REQ + 32,
        &[0, devtype, 0x1234, flags, D9_PP, 0, PPDEV, 0x77],
    );
    p.probe(switch)
}

const HW: u32 = crate::d9dev::create::HARDWARE_VERTEXPROCESSING;
const BLOCK_LEN: u32 = abi::d9::BLOCK_LEN;

#[test]
fn every_row_is_served_so_a_d9_probe_takes_the_device_without_a_gate() {
    let p = P::with_arena(0x6_0000);
    let pp = crate::d9dev::tests::params();
    assert_eq!(d9_probe(&p, 1, HW, BLOCK_LEN, pp, true), hr::S_OK);
    assert_eq!(p.mode(), (probe_mode::NATIVE, refusal::NONE));
    let face = p.g.peek_u32(PPDEV);
    assert_eq!(
        p.t.resolve(&p.g, face).map(|(_, peek)| peek.kind),
        Some(Kind::Device9)
    );
}

#[test]
fn a_covered_d9_probe_creates_the_device_and_writes_its_face() {
    crate::d9dispatch::COVER_ALL.set(true);
    let p = P::with_arena(0x6_0000);
    let pp = crate::d9dev::tests::params();
    let flags = HW | crate::d9dev::create::MULTITHREADED | crate::d9dev::create::FPU_PRESERVE;
    assert_eq!(d9_probe(&p, 1, flags, BLOCK_LEN, pp, true), hr::S_OK);
    crate::d9dispatch::COVER_ALL.set(false);
    assert_eq!(p.mode(), (probe_mode::NATIVE, refusal::NONE));
    let face = p.g.peek_u32(PPDEV);
    let (dev, peek) = p.t.resolve(&p.g, face).unwrap();
    assert_eq!(peek.kind, Kind::Device9);
    assert_eq!(p.count(face), 1);
    assert_eq!(
        peek.domain.word().addr(),
        p.g.host(D9_BLOCK + abi::d9::LOCK)
    );
    let mut guard = p.t.lock(peek.domain);
    let d = guard.device9().unwrap();
    assert_eq!(d.creation, [0, 1, 0x1234, flags]);
    assert_eq!(d.companion, 0x77);
    assert!(!d.ex);
    drop(guard);
    assert_eq!(p.t.peek(dev).map(|p| p.kind), Some(Kind::Device9));
}

#[test]
fn a_d9_probe_refuses_what_the_i686_device_answers_differently() {
    let pp = crate::d9dev::tests::params();
    let mut bad_swap = pp;
    bad_swap[6] = 0;
    let mut no_size = pp;
    no_size[0] = 0;
    let adapter_group = crate::d9dev::create::ADAPTERGROUP_DEVICE;
    let cases: [(u32, u32, u32, [u32; 14], bool, u32); 8] = [
        (1, HW, BLOCK_LEN, pp, false, refusal::SWITCH_OFF),
        (2, HW, BLOCK_LEN, pp, true, refusal::UNCOVERED),
        (
            1,
            HW | adapter_group,
            BLOCK_LEN,
            pp,
            true,
            refusal::UNCOVERED,
        ),
        (1, HW | 1, BLOCK_LEN, pp, true, refusal::UNCOVERED),
        (1, HW | 0x100_0000, BLOCK_LEN, pp, true, refusal::UNCOVERED),
        (1, HW, BLOCK_LEN, bad_swap, true, refusal::UNCOVERED),
        (1, HW, BLOCK_LEN, no_size, true, refusal::UNCOVERED),
        (1, HW, 0x1000, pp, true, refusal::CONTRACT),
    ];
    crate::d9dispatch::COVER_ALL.set(true);
    for (i, (devtype, flags, len, pp, switch, why)) in cases.into_iter().enumerate() {
        let p = P::with_arena(0x6_0000);
        assert_eq!(
            d9_probe(&p, devtype, flags, len, pp, switch),
            hr::S_OK,
            "{i}"
        );
        assert_eq!(p.mode(), (probe_mode::I686, why), "case {i}");
        assert_eq!(p.t.live(), 0, "case {i}");
    }
    let p = P::with_arena(0x6_0000);
    d9_probe(&p, 1, HW, BLOCK_LEN, pp, true);
    assert_eq!(p.mode().0, probe_mode::NATIVE, "the control case");
    let p = P::with_arena(0x6_0000);
    p.req(probe_kind::D3D9_DEVICE, SLAB);
    words(&p.g, REQ + 24, &[D9_BLOCK, BLOCK_LEN]);
    words(&p.g, D9_PP, &pp);
    words(&p.g, REQ + 32, &[1, 1, 0x1234, HW, D9_PP, 0, PPDEV, 0x77]);
    p.probe(true);
    assert_eq!(
        p.mode(),
        (probe_mode::I686, refusal::UNCOVERED),
        "adapter 1"
    );
    crate::d9dispatch::COVER_ALL.set(false);
}

#[test]
fn a_d9_creation_short_of_resources_refuses_before_native_is_decided() {
    crate::d9dispatch::COVER_ALL.set(true);
    let p = P::with_arena(0x6_0000);
    p.g.protect(D9_BLOCK + abi::d9::LOCK, 4);
    let pp = crate::d9dev::tests::params();
    assert_eq!(d9_probe(&p, 1, HW, BLOCK_LEN, pp, true), hr::S_OK);
    crate::d9dispatch::COVER_ALL.set(false);
    assert_eq!(
        p.mode(),
        (probe_mode::I686, refusal::UNCOVERED),
        "880 row 548 L2: the i686 device, never E_OUTOFMEMORY"
    );
    assert_eq!(p.t.live(), 0);
    assert_eq!(p.g.peek_u32(REQ + abi::probe_out::GPU_OWNED), 0);
}

#[test]
fn dxgi_shim_rows_are_not_exported_by_provider() {
    let exported_ids: std::collections::HashSet<u32> = exports().iter().map(|r| r.id).collect();
    for (iface, name) in [
        ("IDXGISwapChain", "SetFullscreenState"),
        ("IDXGISwapChain", "ResizeTarget"),
        ("IDXGIFactory", "CreateSwapChain"),
        ("ID3D11Device", "CreateClassLinkage"),
    ] {
        let m = METHODS
            .iter()
            .find(|m| m.iface == iface && m.name == name)
            .unwrap();
        assert_eq!(m.class(), Some(abi::Class::Shim), "{iface}::{name}");
        assert!(!m.exported(), "{iface}::{name}");
        assert!(!exported_ids.contains(&u32::from(m.id)), "{iface}::{name}");
    }
    for (iface, name) in [
        ("IDXGISwapChain", "GetFullscreenState"),
        ("IDXGISwapChain", "Present"),
    ] {
        let m = METHODS
            .iter()
            .find(|m| m.iface == iface && m.name == name)
            .unwrap();
        assert!(exported_ids.contains(&u32::from(m.id)), "{iface}::{name}");
    }
}

#[test]
fn dxgi_display_private_step_refreshes_display() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::dxgi::reset_display_for_tests();
        }
    }
    let _reset = Reset;
    let p = P::new();
    let run = |blk: u32| {
        words(&p.g, STACK, &[0xdead_beef, blk]);
        let mut call = NdllCallV2 {
            args: [u64::from(abi::DXGI_DISPLAY), u64::from(STACK), 0, 0],
            ..Default::default()
        };
        let rc = entry(
            p.t,
            &p.g,
            &p.p,
            Some(&Drain),
            PRIVATE_ID,
            &mut call,
            &|_| true,
            true,
            dispatch::handler_for::<Arena>,
        );
        (rc, call.pop, call.eax)
    };
    assert_eq!(run(0), (ret_code::RETURN, PRIVATE_POP, hr::E_INVALIDARG));
    let blk = OUT + 0x40;
    p.g.poke(blk, &[0u8; std::mem::size_of::<abi::DisplayBlock>()]);
    assert_eq!(run(blk), (ret_code::RETURN, PRIVATE_POP, hr::E_INVALIDARG));
    let mut w = [0u32; 20];
    w[10..14].copy_from_slice(&[1024, 768, 32, 60]);
    w[14] = 60;
    w[15] = 0x3333;
    w[16] = 10_000_000;
    words(&p.g, blk, &w);
    assert_eq!(run(blk), (ret_code::RETURN, PRIVATE_POP, hr::S_OK));
    let m = crate::dxgi::display().current();
    assert_eq!((m.width, m.height, m.bpp, m.hz), (1024, 768, 32, 60));
}
