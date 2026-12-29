//! The stream differential's native side (docs/designs/d3d-wow64-w3a.md "Stream
//! differential"): diffprog's seeded programs replayed through the native core on an arena guest,
//! every call through ctx::methods::call as the dispatcher makes it (stack words at esp + 4, 32-bit
//! pointers into the arena), the device's ring drained in-process into the same stream text as
//! vmmate-d3d's com/w64diff_tests.rs writes, and the same results log.
//!
//! Runs only when VMMATE_W64DIFF_OUT names an output directory (scripts/d3d-w64-diff.sh); seeds from
//! VMMATE_W64DIFF_SEEDS (default 1,2,3), ops from VMMATE_W64DIFF_OPS (default 4000). Files:
//! <dir>/native-<arch>-<seed>.stream and .results. Objects whose native creation has not landed yet
//! are null with hr E_NOTIMPL; calls this core does not serve yet log "unserved".

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use vmmate_d3d_w64abi::{NdllCallV2, methods::METHODS, ret_code};
use vmmate_gpucmd::Any;

use crate::device::{create_device, destroy_device, lock_of, parts, release_zero};
use crate::diffprog::{self, Arg, Create, Op, Program, Ret};
use crate::exec::{Drain, Executor};
use crate::guest::{Arena, Guest};
use crate::recorder::Recorder;
use crate::slab::Slab;
use crate::table::{Handle, TABLE};

const BASE: u32 = 0x10_0000;
const TEB: u32 = BASE;
const STACK: u32 = BASE + 0x10_0000;
const SCRATCH: u32 = BASE + 0x11_0000;
const LEN: u32 = 0x200_0000;
/// The device's dynamic pool and readback regions (the probe's Probe.dynpool and .readback).
const DYNPOOL: u32 = BASE + 0x180_0000;
const READBACK: u32 = BASE + 0x1c0_0000;
const REGION_LEN: u32 = 0x40_0000;
const E_NOTIMPL: u32 = 0x8000_4001;

/// The capture: one line per drained command while on (com/w64diff_tests.rs's Sink, the same text:
/// producer memory addresses read A, see there).
#[derive(Default)]
struct Sink {
    on: bool,
    lines: Vec<String>,
}

impl Sink {
    fn record(&mut self, a: &Any<'_>, heap: &[u8]) {
        if !self.on {
            return;
        }
        let text = format!("{a:?}");
        let mut line = String::with_capacity(text.len() + 32);
        let mut rest = text.as_str();
        while let Some(i) = rest.find("addr: ") {
            let (head, tail) = rest.split_at(i + 6);
            line.push_str(head);
            let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
            line.push('A');
            rest = &tail[digits..];
        }
        line.push_str(rest);
        let mut hashes = String::new();
        let mut scan = line.as_str();
        while let Some(i) = scan.find("Heap { offset: ") {
            scan = &scan[i + 15..];
            let num = |s: &str| -> (u64, usize) {
                let d = s.bytes().take_while(u8::is_ascii_digit).count();
                (s[..d].parse().unwrap_or(u64::MAX), d)
            };
            let (off, d) = num(scan);
            let Some(l) = scan[d..].strip_prefix(", len: ") else {
                continue;
            };
            let (len, _) = num(l);
            let bytes = usize::try_from(off)
                .ok()
                .zip(usize::try_from(len).ok())
                .and_then(|(o, n)| heap.get(o..o.checked_add(n)?));
            match bytes {
                Some(b) => {
                    let _ = write!(hashes, " h={:016x}", crate::recorder::dump_hash(b));
                }
                None => hashes.push_str(" h=out-of-heap"),
            }
        }
        line.push_str(&hashes);
        self.lines.push(line);
    }
}

/// Bump memory in the arena for one call's (or one creation's) pointed-at data.
struct Bump {
    next: u32,
}

impl Bump {
    fn new() -> Bump {
        Bump { next: SCRATCH }
    }

    /// bytes, in room.max(len) zeroed bytes (8-aligned, never empty); its guest address.
    fn put(&mut self, g: &Arena, bytes: &[u8], room: usize) -> u32 {
        let n = room.max(bytes.len()).max(1).next_multiple_of(8) as u32;
        let at = self.next;
        assert!(at + n <= DYNPOOL, "w64diff: scratch exhausted");
        self.next += n;
        g.poke(at, &vec![0u8; n as usize]);
        g.poke(at, bytes);
        at
    }
}

fn words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(2 * b.len());
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

fn name_of(names: &HashMap<u32, String>, p: u32) -> String {
    if p == 0 {
        return "null".into();
    }
    names.get(&p).cloned().unwrap_or_else(|| "?".into())
}

/// The i686 thunk's Release on face: lock xadd -1; at 0 the crossing.
fn release(g: &Arena, face: u32) {
    if face == 0 {
        return;
    }
    let addr = g.peek_u32(face + 4);
    // SAFETY: a live face's count word is an arena word (Arena::host), 4-byte aligned.
    let count = unsafe { &*(g.host(addr) as usize as *const AtomicU32) };
    if count.fetch_sub(1, Ordering::SeqCst) == 1 {
        let _ = release_zero(&TABLE, g, Handle(g.peek_u32(face + 8)));
    }
}

/// The i686 GUID bytes of a u128 IID.
fn guid(v: u128) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0..4].copy_from_slice(&((v >> 96) as u32).to_le_bytes());
    b[4..6].copy_from_slice(&((v >> 80) as u16).to_le_bytes());
    b[6..8].copy_from_slice(&((v >> 64) as u16).to_le_bytes());
    b[8..16].copy_from_slice(&(v as u64).to_be_bytes());
    b
}

const IID_ID3D11_DEVICE: u128 = 0xdb6f6ddb_ac77_4e88_8253_819df9bbf140;

/// Creates object o natively through W3b's device methods, as com/w64diff_tests.rs creates it
/// through ID3D11Device(1): its face (0: failed, or a slot) and the HRESULT.
fn create(g: &Arena, dev: Handle, o: &Create, p: &Program, objs: &[u32]) -> (u32, u32) {
    use crate::table::Kind;
    use crate::{queries, resource, shaders, states, views};
    use diffprog::Stage;
    let mut m = Bump::new();
    m.next = SCRATCH + 0x100_0000;
    let out = m.put(g, &[], 4);
    let t = &TABLE;
    let res = |i: &usize| objs[*i];
    let hr = match o {
        Create::Buffer { desc, init } => {
            let d = m.put(g, &words(desc), 0);
            let i = match init {
                Some(b) => {
                    let p = m.put(g, b, 0);
                    m.put(g, &words(&[p, 0, 0]), 0)
                }
                None => 0,
            };
            resource::create_buffer(t, g, dev, d, i, out)
        }
        Create::Texture2D { desc } => {
            let d = m.put(g, &words(desc), 0);
            resource::create_texture(t, g, dev, 2, d, 0, out)
        }
        Create::Srv { res: r, desc } => {
            let d = desc.map_or(0, |w| m.put(g, &words(&w), 0));
            views::create_shader_resource_view(t, g, dev, res(r), d, out)
        }
        Create::Rtv { res: r, desc } => {
            let d = desc.map_or(0, |w| m.put(g, &words(&w), 0));
            views::create_render_target_view(t, g, dev, res(r), d, out)
        }
        Create::Dsv { res: r, desc } => {
            let d = desc.map_or(0, |w| m.put(g, &words(&w), 0));
            views::create_depth_stencil_view(t, g, dev, res(r), d, out)
        }
        Create::Uav { res: r, desc } => {
            let d = desc.map_or(0, |w| m.put(g, &words(&w), 0));
            views::create_unordered_access_view(t, g, dev, res(r), d, out)
        }
        Create::Shader { stage, code } => {
            let kind = match stage {
                Stage::Vertex => Kind::VertexShader,
                Stage::Pixel => Kind::PixelShader,
                Stage::Geometry => Kind::GeometryShader,
                Stage::Hull => Kind::HullShader,
                Stage::Domain => Kind::DomainShader,
                Stage::Compute => Kind::ComputeShader,
            };
            let c = m.put(g, code, 0);
            shaders::create_shader(t, g, dev, kind, c, code.len() as u32, out)
        }
        Create::InputLayout { elems, vs } => {
            let Create::Shader { code, .. } = &p.objects[*vs] else {
                return (0, 0x8007_0057);
            };
            let mut descs = Vec::with_capacity(elems.len() * 7);
            for e in elems {
                let name = m.put(g, &e.semantic.bytes().chain([0]).collect::<Vec<u8>>(), 0);
                descs.extend_from_slice(&[
                    name,
                    e.index,
                    e.format,
                    e.slot,
                    e.offset,
                    u32::from(e.per_instance),
                    e.step,
                ]);
            }
            let d = m.put(g, &words(&descs), 0);
            let c = m.put(g, code, 0);
            states::create_input_layout(t, g, dev, d, elems.len() as u32, c, code.len() as u32, out)
        }
        Create::Blend(b) => states::create_blend_state(t, g, dev, m.put(g, b, 0), out),
        Create::Rasterizer(b) => states::create_rasterizer_state(t, g, dev, m.put(g, b, 0), out),
        Create::DepthStencil(b) => {
            states::create_depth_stencil_state(t, g, dev, m.put(g, b, 0), out)
        }
        Create::Sampler(b) => states::create_sampler_state(t, g, dev, m.put(g, b, 0), out),
        Create::Query { query, misc } => {
            queries::create_query(t, g, dev, m.put(g, &words(&[*query, *misc]), 0), out)
        }
        Create::Predicate { query, misc } => {
            queries::create_predicate(t, g, dev, m.put(g, &words(&[*query, *misc]), 0), out)
        }
        Create::Deferred => queries::create_deferred_context(t, g, dev, 0, out),
        Create::ContextState => {
            let levels = m.put(g, &words(&[0xb000]), 0);
            let iid = m.put(g, &guid(IID_ID3D11_DEVICE), 0);
            queries::create_device_context_state(t, g, dev, 0, levels, 1, 7, iid, 0, out)
        }
        Create::Slot => return (0, 0),
    };
    match hr {
        Ok(hr) => (g.peek_u32(out), hr),
        Err(_) => (0, E_NOTIMPL),
    }
}

fn arch() -> &'static str {
    std::env::consts::ARCH
}

/// The W0 method id of diffprog's method (looked up by name: no numbering assumed).
fn id_of(iface: &str, name: &str) -> Option<u16> {
    METHODS
        .iter()
        .position(|m| m.iface == iface && m.name == name)
        .map(|i| i as u16)
}

/// The in-process drain standing in for an executor, as vmmate-d3d's com/w64diff_tests.rs runs
/// (its header's "executor 1 (stand-in)"): resources keep the CPU shadows a device with an executor
/// keeps (retire2::keeps_shadow), so copies and maps see what the i686 front sees.
struct StandIn;

impl Executor for StandIn {
    fn recorder(&self) -> Option<Recorder> {
        Drain.recorder()
    }

    fn real(&self) -> bool {
        true
    }
}

/// Program p replayed on a fresh native device: the stream and results text.
/// odd: the guest's FP control state around every call (fpcr::ODD[k]; None: the default).
fn run(p: &Program, odd: Option<usize>) -> (String, String) {
    // one replay at a time: every run's arena attaches the same guest regions, at other hosts
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    crate::ctx::call::set_tails(crate::ctx::call::Tails {
        wait: 0x5000_0000,
        av: 0x5000_0010,
        wake: 0x5000_0020,
        tls: [1, 2],
        slots: BASE + 0x1000,
    });
    let g = Arena::new(BASE, LEN as usize);
    let dir = (0..200).map(|i| 0x7000_0000 + 4 * i).collect();
    let slab = Arc::new(Mutex::new(
        Slab::new(BASE + 0x3000, 0x10_0000 - 0x3000, dir).unwrap(),
    ));
    let made = create_device(&TABLE, &g, &slab, &StandIn, 0xb000, 0, true).expect("native device");
    // what W3b's probe does once its hook lands: the guest regions Map hands out
    with_dev(made.device, |st, _| {
        let region = |base| crate::ctx::xfer::xfer_mem::Region {
            base,
            len: REGION_LEN,
            host: g.host(base) as usize,
        };
        // SAFETY: the arena outlives the device's use of the regions (destroy_device detaches
        // them at the end of the run).
        let ok = unsafe {
            st.ctx.xfer.attach(
                region(DYNPOOL),
                region(READBACK),
                0xb000,
                crate::devquery::caps11_next(),
            )
        };
        assert!(ok, "w64diff: regions attached");
    });
    let dev = made.device;
    let sink: Arc<Mutex<Sink>> = Arc::default();
    {
        let mut guard = lock_of(&TABLE, dev).ok().flatten().expect("device lock");
        let (st, _) = parts(&mut guard).expect("device");
        let r = st.recorder.as_mut().expect("recorder");
        let s2 = sink.clone();
        let kick = r
            .drain_kick_with(move |a, heap| s2.lock().unwrap().record(a, heap))
            .expect("capturing kick");
        r.set_kick(kick);
    }
    sink.lock().unwrap().on = true;
    let flush = || {
        let mut guard = lock_of(&TABLE, dev).ok().flatten().expect("device lock");
        if let Some(r) = parts(&mut guard).and_then(|(st, _)| st.recorder.as_mut()) {
            r.flush();
        }
    };

    let header = format!(
        "# w64diff v{} seed {} arch native-{} executor 1 (stand-in) gpu_indirect {} rescue {}",
        diffprog::VERSION,
        p.seed,
        arch(),
        u8::from(crate::indirect::gpu_indirect()),
        u8::from(crate::indirect::rescue())
    );
    let mut results = format!("{header}\n");
    let mut objs = vec![0u32; p.objects.len()];
    for (i, o) in p.objects.iter().enumerate() {
        let (face, hr) = create(&g, dev, o, p, &objs);
        if face != 0 && matches!(o, Create::Buffer { .. }) {
            // W3b's CreateBuffer hook, until it lands: DYNAMIC buffers map in place
            let h = Handle(g.peek_u32(face + 8));
            with_dev(dev, |st, objs| {
                let rec = st.recorder.as_ref().expect("recorder");
                if let Some(crate::objects::Obj::Buffer(b)) =
                    objs.get_mut(h, crate::table::Kind::Buffer)
                    && b.ctx.dynamic.is_none()
                {
                    b.ctx.dynamic =
                        crate::ctx::xfer::dynamic_for(&mut st.ctx.xfer, rec, b.id, &b.desc);
                }
            });
        }
        objs[i] = face;
        let _ = writeln!(
            results,
            "obj {i} {} hr={hr:#010x} {}",
            o.kind(),
            if face == 0 { "null" } else { "ok" }
        );
    }
    let imm = made.context.expect("immediate context").1;
    let faces: Vec<u32> = std::iter::once(imm)
        .chain(p.deferred().into_iter().map(|i| objs[i]))
        .collect();
    let mut names: HashMap<u32, String> = HashMap::new();
    names.insert(made.device_face, "dev".into());
    for (k, c) in faces.iter().enumerate() {
        names.insert(*c, format!("ctx{k}"));
    }
    for (i, &o) in objs.iter().enumerate() {
        if o != 0 {
            names.insert(o, format!("#{i}"));
        }
    }
    flush();
    sink.lock().unwrap().lines.push("SETUP-END".into());

    let mut last_map: Option<u32> = None;
    for (n, op) in p.ops.iter().enumerate() {
        let c = match op {
            Op::WriteMapped { offset, bytes } => {
                if let Some(base) = last_map {
                    let _ = g.write(base + offset, bytes);
                }
                let _ = writeln!(
                    results,
                    "op {n} write {}",
                    if last_map.is_some() {
                        "done"
                    } else {
                        "skipped"
                    }
                );
                continue;
            }
            Op::Call(c) => c,
        };
        last_map = None;
        let mut mem = Bump::new();
        let resolve = |o: &Option<usize>| o.map_or(0, |i| objs[i]);
        let mut args: Vec<u32> = Vec::with_capacity(c.args.len());
        for a in &c.args {
            args.push(match a {
                Arg::U32(v) => *v,
                Arg::F32(v) => v.to_bits(),
                Arg::Obj(o) => resolve(o),
                Arg::ObjArray(v) => {
                    let f: Vec<u32> = v.iter().map(resolve).collect();
                    mem.put(&g, &words(&f), 0)
                }
                Arg::Blob(b) | Arg::InOut(b) => mem.put(&g, b, 0),
                Arg::Out(len) | Arg::OutClock(len) => mem.put(&g, &[], *len as usize),
                Arg::OutObjs(k) => mem.put(&g, &[], *k as usize * 4),
                Arg::NewObj(_) => mem.put(&g, &[], 4),
                Arg::OutMapped => mem.put(&g, &[], 12),
                Arg::Null => 0,
            });
        }
        let m = c.method();
        let this = faces[usize::from(c.ctx)];
        let mut stack = vec![0u32, this];
        stack.extend_from_slice(&args);
        g.poke(STACK, &words(&stack));
        let mut call = NdllCallV2 {
            teb32: u64::from(TEB),
            esp: u64::from(STACK),
            ..Default::default()
        };
        let served = id_of(m.iface, m.name).and_then(|id| {
            let guest_fp = crate::fpcr::read();
            if let Some(k) = odd {
                crate::fpcr::write(crate::fpcr::ODD[k]);
            }
            let r = crate::ctx::methods::call(&g, id, &mut call, false)
                .map(|rc| (rc, call.eax))
                .or_else(|| {
                    let h = crate::dispatch::handler_for::<Arena>(id)?;
                    let eax = crate::dispatch::call(&TABLE, &g, id, STACK, Some(h)).ok()?;
                    Some((ret_code::RETURN, eax))
                });
            crate::fpcr::write(guest_fp);
            r
        });
        let mut line = format!("op {n} {} ", c.name());
        let ret = match served {
            Some((rc, eax)) if rc == ret_code::RETURN => eax,
            Some((rc, _)) => {
                let _ = write!(line, "tail{rc} ");
                0
            }
            None => {
                line.push_str("unserved ");
                0
            }
        };
        match m.ret {
            Ret::Void => line.push_str("void"),
            Ret::Hresult | Ret::U32 | Ret::F32 => {
                let _ = write!(line, "{ret:#010x}");
            }
        }
        let mut releases = Vec::new();
        for (a, &w) in c.args.iter().zip(&args) {
            let read = |len: usize| -> Vec<u8> {
                let mut b = vec![0u8; len];
                let _ = g.read(w, &mut b);
                b
            };
            match a {
                Arg::InOut(b) => {
                    let _ = write!(line, " inout={}", hex(&read(b.len())));
                }
                Arg::Out(len) => {
                    let _ = write!(line, " out={}", hex(&read(*len as usize)));
                }
                Arg::OutClock(len) => {
                    let set = read(*len as usize).iter().any(|x| *x != 0);
                    let _ = write!(line, " clock={}", if set { "set" } else { "0" });
                }
                Arg::OutObjs(k) => {
                    let got: Vec<u32> = (0..*k).map(|i| g.peek_u32(w + 4 * i)).collect();
                    let shown: Vec<String> = got.iter().map(|p| name_of(&names, *p)).collect();
                    let _ = write!(line, " objs=[{}]", shown.join(" "));
                    releases.extend(got.into_iter().filter(|p| *p != 0));
                }
                Arg::NewObj(k) => {
                    let got = g.peek_u32(w);
                    let old = std::mem::replace(&mut objs[*k], got);
                    names.retain(|p, _| *p != old);
                    if got != 0 {
                        names.insert(got, format!("#{k}"));
                    }
                    let _ = write!(line, " new#{k}={}", if got == 0 { "null" } else { "set" });
                    releases.push(old);
                }
                Arg::OutMapped => {
                    let (pd, rp, dp) = (g.peek_u32(w), g.peek_u32(w + 4), g.peek_u32(w + 8));
                    let _ = write!(
                        line,
                        " mapped={} rp={rp} dp={dp}",
                        if pd == 0 { "null" } else { "ptr" }
                    );
                    if ret == 0 && pd != 0 {
                        last_map = Some(pd);
                    }
                }
                _ => {}
            }
        }
        for p in releases {
            release(&g, p);
        }
        results.push_str(&line);
        results.push('\n');
    }
    flush();
    let mut stream = format!("{header}\n");
    {
        let mut s = sink.lock().unwrap();
        s.lines.push("END".into());
        s.on = false;
        for l in &s.lines {
            stream.push_str(l);
            stream.push('\n');
        }
    }
    for &o in objs.iter().rev() {
        release(&g, o);
    }
    // the device and immediate context references are never released: destroy the device here,
    // so its recorder frees the retired dynamic ranges and the regions leave the process-wide
    // heaps before the arena goes (a heap left behind refuses the next run's arena at another host)
    {
        let mut guard = lock_of(&TABLE, dev).ok().flatten().expect("device lock");
        destroy_device(&g, &mut guard);
    }
    crate::dxgi::run_deferred(crate::calltls::CallTls::here(), &TABLE, &g);
    assert_eq!(
        (
            crate::ctx::xfer::xfer_mem::free_bytes(DYNPOOL),
            crate::ctx::xfer::xfer_mem::free_bytes(READBACK)
        ),
        (0, 0),
        "w64diff: the run's regions are detached with its device"
    );
    (stream, results)
}

#[test]
fn w64diff_native_streams() {
    let Some(dir) = std::env::var_os("VMMATE_W64DIFF_OUT") else {
        eprintln!("w64diff_native_streams: skipped: VMMATE_W64DIFF_OUT is not set");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("output directory");
    let seeds = std::env::var("VMMATE_W64DIFF_SEEDS").unwrap_or_else(|_| "1,2,3".into());
    let ops: usize = std::env::var("VMMATE_W64DIFF_OPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4000);
    let odd = match std::env::var("VMMATE_W64DIFF_FPCR").ok().as_deref() {
        Some("odd0") => Some(0),
        Some("odd1") => Some(1),
        _ => None,
    };
    let tag = odd.map_or(String::new(), |k| format!("-odd{k}"));
    for seed in seeds
        .split(',')
        .filter_map(|s| s.trim().parse::<u64>().ok())
    {
        let p = diffprog::generate(seed, ops);
        let (stream, results) = run(&p, odd);
        let base = dir.join(format!("native-{}{tag}-{seed}", arch()));
        std::fs::write(base.with_extension("stream"), &stream).expect("stream file");
        std::fs::write(base.with_extension("results"), &results).expect("results file");
        let unserved = results.lines().filter(|l| l.contains(" unserved ")).count();
        eprintln!(
            "w64diff_native_streams: seed {seed}: {} ops, {} stream lines, {unserved} unserved",
            p.ops.len(),
            stream.lines().count()
        );
    }
}

/// A short program replays without panicking (no output files).
#[test]
fn w64diff_native_smoke() {
    let p = diffprog::generate(7, 200);
    let (stream, results) = run(&p, None);
    assert!(stream.contains("\nSETUP-END\n") && stream.ends_with("END\n"));
    let ops: Vec<&str> = results.lines().filter(|l| l.starts_with("op ")).collect();
    assert_eq!(ops.len(), 200);
    let mut finishes = 0usize;
    for (op, line) in p.ops.iter().zip(&ops) {
        if let Op::Call(c) = op
            && c.ctx != 0
            && c.method().name == "FinishCommandList"
            && !matches!(c.args.get(1), Some(Arg::Null))
        {
            assert!(
                line.contains("ID3D11DeviceContext::FinishCommandList 0x00000000 "),
                "{line}"
            );
            finishes += 1;
        }
    }
    assert!(finishes > 0, "no deferred FinishCommandList in smoke");
}

/// The guest's odd FP states around the calls change neither the stream nor the results.
#[test]
fn w64diff_native_odd_fpcr_is_invisible() {
    let p = diffprog::generate(11, 400);
    let plain = run(&p, None);
    let first = |a: &str, b: &str| {
        a.lines()
            .zip(b.lines())
            .find(|(x, y)| x != y)
            .map(|(x, y)| format!("\n- {x}\n+ {y}"))
            .unwrap_or_default()
    };
    for k in [None, Some(0), Some(1)] {
        let (s, r) = run(&p, k);
        assert!(
            s == plain.0 && r == plain.1,
            "{k:?} changed the stream or results:{}{}",
            first(&plain.0, &s),
            first(&plain.1, &r)
        );
    }
}

/// body on the locked device's state and objects.
fn with_dev<R>(
    dev: Handle,
    body: impl FnOnce(&mut crate::objects::DeviceState, &mut crate::table::Objs<'_>) -> R,
) -> R {
    let mut guard = lock_of(&TABLE, dev).ok().flatten().expect("device lock");
    let (st, mut objs) = parts(&mut guard).expect("device");
    body(st, &mut objs)
}
