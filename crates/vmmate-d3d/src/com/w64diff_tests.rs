//! The stream differential's i686 side (docs/designs/d3d-wow64-w3a.md "Stream
//! differential"): the seeded programs of vmmate-d3d-ndll's diffprog.rs replayed through this
//! DLL's real COM objects, every call through the context's own vtable, with the device's ring
//! drained in-process and every command written to a file (Debug text, plus the FNV-1a hash of
//! each upload heap payload), next to a log of what every call returned. The native core replays
//! the same programs (scripts/d3d-w64-diff.sh compares the streams).
//!
//! Runs only when VMMATE_W64DIFF_OUT names an output directory; seeds from VMMATE_W64DIFF_SEEDS
//! (default 1,2,3), ops per seed from VMMATE_W64DIFF_OPS (default 4000). Files:
//! <dir>/<arch>-<seed>.stream, .results and .program (the rendered program).
//!
//! Stream lines: a '#' header; the setup's commands; SETUP-END; the calls' commands; END. In a
//! command line, every heap payload (Heap { offset, len }) is followed by h=<fnv of its bytes>,
//! and every producer memory address (BufferMemory, ReadbackMemory, occlusion cells) reads A: where
//! the producer's memory lies, and whether a range freed earlier comes back at the same address, is
//! the allocator's (VirtualAlloc's one address space here, the guest dynamic pool and host memory
//! natively), not part of the stream's meaning.

use std::collections::HashMap;
use std::fmt::Write as _;

use vmmate_gpucmd::Any;

use super::*;

#[path = "../../../vmmate-d3d-ndll/src/diffprog.rs"]
mod diffprog;
use diffprog::{Arg, Create, Op, Program, Ret, Stage};

/// The capture: one line per drained command while on.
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

/// Calls method slot of the interface at this with one machine word per argument.
///
/// # Safety
/// this is a live interface pointer whose vtable has slot, and the method takes words.len()
/// pointer-sized (or smaller integer) arguments, each valid for it.
unsafe fn invoke(this: usize, slot: u16, w: &[usize]) -> usize {
    type F0 = unsafe extern "system" fn(usize) -> usize;
    type F1 = unsafe extern "system" fn(usize, usize) -> usize;
    type F2 = unsafe extern "system" fn(usize, usize, usize) -> usize;
    type F3 = unsafe extern "system" fn(usize, usize, usize, usize) -> usize;
    type F4 = unsafe extern "system" fn(usize, usize, usize, usize, usize) -> usize;
    type F5 = unsafe extern "system" fn(usize, usize, usize, usize, usize, usize) -> usize;
    type F6 = unsafe extern "system" fn(usize, usize, usize, usize, usize, usize, usize) -> usize;
    type F7 =
        unsafe extern "system" fn(usize, usize, usize, usize, usize, usize, usize, usize) -> usize;
    type F8 = unsafe extern "system" fn(
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
    ) -> usize;
    type F9 = unsafe extern "system" fn(
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
    ) -> usize;
    // SAFETY: per the contract (a COM object's first word is its vtable).
    unsafe {
        let f = *(*(this as *const *const usize)).add(usize::from(slot));
        match *w {
            [] => std::mem::transmute::<usize, F0>(f)(this),
            [a] => std::mem::transmute::<usize, F1>(f)(this, a),
            [a, b] => std::mem::transmute::<usize, F2>(f)(this, a, b),
            [a, b, c] => std::mem::transmute::<usize, F3>(f)(this, a, b, c),
            [a, b, c, d] => std::mem::transmute::<usize, F4>(f)(this, a, b, c, d),
            [a, b, c, d, e] => std::mem::transmute::<usize, F5>(f)(this, a, b, c, d, e),
            [a, b, c, d, e, g] => std::mem::transmute::<usize, F6>(f)(this, a, b, c, d, e, g),
            [a, b, c, d, e, g, h] => std::mem::transmute::<usize, F7>(f)(this, a, b, c, d, e, g, h),
            [a, b, c, d, e, g, h, i] => {
                std::mem::transmute::<usize, F8>(f)(this, a, b, c, d, e, g, h, i)
            }
            [a, b, c, d, e, g, h, i, j] => {
                std::mem::transmute::<usize, F9>(f)(this, a, b, c, d, e, g, h, i, j)
            }
            _ => panic!("{} arguments", w.len()),
        }
    }
}

/// IUnknown::Release through the pointer's own vtable.
///
/// # Safety
/// p holds a reference the caller owns.
unsafe fn release(p: usize) {
    if p != 0 {
        // SAFETY: per the contract.
        unsafe { invoke(p, 2, &[]) };
    }
}

/// A descriptor struct from its i686 bytes (descriptors hold no pointers: the same on x86_64).
fn desc<T: Copy>(b: &[u8]) -> T {
    assert_eq!(
        std::mem::size_of::<T>(),
        b.len(),
        "{}",
        std::any::type_name::<T>()
    );
    // SAFETY: b has exactly size_of::<T>() bytes; T is a plain-old-data D3D11 descriptor.
    unsafe { std::ptr::read_unaligned(b.as_ptr().cast::<T>()) }
}

fn words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Creates object o through the device (earlier objects' pointers in objs); its raw interface
/// pointer (0: creation failed, or a slot) and the HRESULT.
fn create(d: &ID3D11Device, o: &Create, p: &Program, objs: &[usize]) -> (usize, HRESULT) {
    fn done<T: Interface>(r: Result<()>, out: Option<T>) -> (usize, HRESULT) {
        let hr = r.map_or_else(|e| e.code(), |()| S_OK);
        (out.map_or(0, |o| o.into_raw() as usize), hr)
    }
    let resource = |i: usize| {
        let p = objs[i] as *mut c_void;
        // SAFETY: a live buffer or texture pointer, whose interface derives from ID3D11Resource.
        unsafe { ID3D11Resource::from_raw_borrowed(&p) }.cloned()
    };
    // SAFETY: valid descriptors and out pointers; pointers into locals live for the call.
    unsafe {
        match o {
            Create::Buffer { desc: dw, init } => {
                let data = init.as_ref().map(|b| D3D11_SUBRESOURCE_DATA {
                    pSysMem: b.as_ptr().cast(),
                    SysMemPitch: 0,
                    SysMemSlicePitch: 0,
                });
                let mut out = None;
                let r = d.CreateBuffer(
                    &desc(&words(dw)),
                    data.as_ref().map(|x| x as *const _),
                    Some(&mut out),
                );
                done(r, out)
            }
            Create::Texture2D { desc: dw } => {
                let mut out = None;
                let r = d.CreateTexture2D(&desc(&words(dw)), None, Some(&mut out));
                done(r, out)
            }
            Create::Srv { res, desc: dw } => {
                let Some(res) = resource(*res) else {
                    return (0, E_INVALIDARG);
                };
                let v = dw.map(|w| desc::<D3D11_SHADER_RESOURCE_VIEW_DESC>(&words(&w)));
                let mut out = None;
                let r = d.CreateShaderResourceView(
                    &res,
                    v.as_ref().map(|x| x as *const _),
                    Some(&mut out),
                );
                done(r, out)
            }
            Create::Rtv { res, desc: dw } => {
                let Some(res) = resource(*res) else {
                    return (0, E_INVALIDARG);
                };
                let v = dw.map(|w| desc::<D3D11_RENDER_TARGET_VIEW_DESC>(&words(&w)));
                let mut out = None;
                let r = d.CreateRenderTargetView(
                    &res,
                    v.as_ref().map(|x| x as *const _),
                    Some(&mut out),
                );
                done(r, out)
            }
            Create::Dsv { res, desc: dw } => {
                let Some(res) = resource(*res) else {
                    return (0, E_INVALIDARG);
                };
                let v = dw.map(|w| desc::<D3D11_DEPTH_STENCIL_VIEW_DESC>(&words(&w)));
                let mut out = None;
                let r = d.CreateDepthStencilView(
                    &res,
                    v.as_ref().map(|x| x as *const _),
                    Some(&mut out),
                );
                done(r, out)
            }
            Create::Uav { res, desc: dw } => {
                let Some(res) = resource(*res) else {
                    return (0, E_INVALIDARG);
                };
                let v = dw.map(|w| desc::<D3D11_UNORDERED_ACCESS_VIEW_DESC>(&words(&w)));
                let mut out = None;
                let r = d.CreateUnorderedAccessView(
                    &res,
                    v.as_ref().map(|x| x as *const _),
                    Some(&mut out),
                );
                done(r, out)
            }
            Create::Shader { stage, code } => match stage {
                Stage::Vertex => {
                    let mut out = None;
                    done(d.CreateVertexShader(code, None, Some(&mut out)), out)
                }
                Stage::Pixel => {
                    let mut out = None;
                    done(d.CreatePixelShader(code, None, Some(&mut out)), out)
                }
                Stage::Geometry => {
                    let mut out = None;
                    done(d.CreateGeometryShader(code, None, Some(&mut out)), out)
                }
                Stage::Hull => {
                    let mut out = None;
                    done(d.CreateHullShader(code, None, Some(&mut out)), out)
                }
                Stage::Domain => {
                    let mut out = None;
                    done(d.CreateDomainShader(code, None, Some(&mut out)), out)
                }
                Stage::Compute => {
                    let mut out = None;
                    done(d.CreateComputeShader(code, None, Some(&mut out)), out)
                }
            },
            Create::InputLayout { elems, vs } => {
                let Create::Shader { code, .. } = &p.objects[*vs] else {
                    return (0, E_INVALIDARG);
                };
                let names: Vec<Vec<u8>> = elems
                    .iter()
                    .map(|e| e.semantic.bytes().chain([0]).collect())
                    .collect();
                let descs: Vec<D3D11_INPUT_ELEMENT_DESC> = elems
                    .iter()
                    .zip(&names)
                    .map(|(e, n)| D3D11_INPUT_ELEMENT_DESC {
                        SemanticName: PCSTR(n.as_ptr()),
                        SemanticIndex: e.index,
                        Format: DXGI_FORMAT(e.format as i32),
                        InputSlot: e.slot,
                        AlignedByteOffset: e.offset,
                        InputSlotClass: if e.per_instance {
                            D3D11_INPUT_PER_INSTANCE_DATA
                        } else {
                            D3D11_INPUT_PER_VERTEX_DATA
                        },
                        InstanceDataStepRate: e.step,
                    })
                    .collect();
                let mut out = None;
                done(d.CreateInputLayout(&descs, code, Some(&mut out)), out)
            }
            Create::Blend(b) => {
                let mut out = None;
                done(d.CreateBlendState(&desc(b), Some(&mut out)), out)
            }
            Create::Rasterizer(b) => {
                let mut out = None;
                done(d.CreateRasterizerState(&desc(b), Some(&mut out)), out)
            }
            Create::DepthStencil(b) => {
                let mut out = None;
                done(d.CreateDepthStencilState(&desc(b), Some(&mut out)), out)
            }
            Create::Sampler(b) => {
                let mut out = None;
                done(d.CreateSamplerState(&desc(b), Some(&mut out)), out)
            }
            Create::Query { query, misc } => {
                let mut out = None;
                done(
                    d.CreateQuery(&desc(&words(&[*query, *misc])), Some(&mut out)),
                    out,
                )
            }
            Create::Predicate { query, misc } => {
                let mut out = None;
                done(
                    d.CreatePredicate(&desc(&words(&[*query, *misc])), Some(&mut out)),
                    out,
                )
            }
            Create::Deferred => {
                let mut out = None;
                done(d.CreateDeferredContext(0, Some(&mut out)), out)
            }
            Create::ContextState => {
                let Ok(d1) = d.cast::<ID3D11Device1>() else {
                    return (0, E_NOINTERFACE);
                };
                let mut out = None;
                let r = d1.CreateDeviceContextState(
                    0,
                    &[D3D_FEATURE_LEVEL_11_0],
                    D3D11_SDK_VERSION,
                    &ID3D11Device::IID,
                    None,
                    Some(&mut out),
                );
                done(r, out)
            }
            Create::Slot => (0, S_OK),
        }
    }
}

/// An interface pointer a call returned, as the object it is ("null", "?" for one we never made).
fn name_of(names: &HashMap<usize, String>, p: usize) -> String {
    if p == 0 {
        return "null".into();
    }
    names.get(&p).cloned().unwrap_or_else(|| "?".into())
}

fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(2 * b.len());
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

/// The architecture's file prefix.
fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86" => "i686",
        a => a,
    }
}

/// Program p replayed on a fresh device: the stream and results text, and the calls' time.
fn run(p: &Program) -> (String, String, std::time::Duration) {
    crate::indirect::force(Some(true));
    crate::indirect::force_rescue(Some(true));
    crate::com::NO_EXECUTOR.set(true);
    crate::com::STAND_IN.set(true);
    let (d, imm) = super::release_tests::device();
    crate::com::NO_EXECUTOR.set(false);
    crate::com::STAND_IN.set(false);
    let (gpu, executor) = device_gpu(&d).expect("our device");
    let sink: Arc<Mutex<Sink>> = Arc::default();
    let s2 = sink.clone();
    let kick = rec(&gpu, |r| {
        r.drain_kick_with(move |a, heap| s2.lock().unwrap().record(a, heap))
    })
    .flatten()
    .expect("capturing kick");
    let _ = rec(&gpu, |r| r.set_kick(kick));
    sink.lock().unwrap().on = true;

    let mut env: Vec<String> = std::env::vars()
        .filter(|(k, _)| {
            (k.starts_with("VMMATE_") || k.starts_with("VMMATE_"))
                && !k.starts_with("VMMATE_W64DIFF")
        })
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    env.sort();
    let header = format!(
        "# w64diff v{} seed {} arch {} executor {} (stand-in) gpu_indirect 1 rescue 1 env [{}]",
        diffprog::VERSION,
        p.seed,
        arch(),
        u8::from(executor),
        env.join(" ")
    );
    let mut results = format!("{header}\n");

    let mut objs = vec![0usize; p.objects.len()];
    for (i, o) in p.objects.iter().enumerate() {
        let (ptr, hr) = create(&d, o, p, &objs);
        objs[i] = ptr;
        let _ = writeln!(
            results,
            "obj {i} {} hr={:#010x} {}",
            o.kind(),
            hr.0 as u32,
            if ptr == 0 { "null" } else { "ok" }
        );
    }
    let faces: Vec<ID3D11DeviceContext4> = std::iter::once(imm.clone())
        .chain(p.deferred().into_iter().map(|i| {
            let raw = objs[i] as *mut c_void;
            // SAFETY: a live deferred context pointer (object i).
            unsafe { ID3D11DeviceContext::from_raw_borrowed(&raw) }
                .expect("deferred context created")
                .clone()
        }))
        .map(|c| {
            c.cast::<ID3D11DeviceContext4>()
                .expect("ID3D11DeviceContext4")
        })
        .collect();
    let mut names: HashMap<usize, String> = HashMap::new();
    names.insert(d.as_raw() as usize, "dev".into());
    for (k, c) in faces.iter().enumerate() {
        names.insert(c.as_raw() as usize, format!("ctx{k}"));
    }
    for (i, &o) in objs.iter().enumerate() {
        if o != 0 {
            names.insert(o, format!("#{i}"));
        }
    }
    let _ = rec(&gpu, |r| r.flush());
    sink.lock().unwrap().lines.push("SETUP-END".into());

    let t0 = std::time::Instant::now();
    let mut last_map: Option<usize> = None;
    for (n, op) in p.ops.iter().enumerate() {
        let c = match op {
            Op::WriteMapped { offset, bytes } => {
                if let Some(base) = last_map {
                    // SAFETY: the preceding Map's pData; the generator keeps offset + len inside
                    // the subresource's first row.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            bytes.as_ptr(),
                            (base + *offset as usize) as *mut u8,
                            bytes.len(),
                        )
                    };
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
        // per argument: the memory its pointer points at (u64s: 8-byte aligned, never empty)
        let mut mem: Vec<Vec<u64>> = Vec::new();
        let mut buf = |bytes: &[u8], room: usize| -> usize {
            let mut v = vec![0u64; room.max(bytes.len()).div_ceil(8).max(1)];
            // SAFETY: v has at least bytes.len() bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    v.as_mut_ptr().cast::<u8>(),
                    bytes.len(),
                )
            };
            let p = v.as_ptr() as usize;
            mem.push(v);
            p
        };
        let ptr_bytes =
            |v: &[usize]| -> Vec<u8> { v.iter().flat_map(|x| x.to_ne_bytes()).collect() };
        let resolve = |o: &Option<usize>| o.map_or(0, |i| objs[i]);
        let mut words: Vec<usize> = Vec::new();
        let mut f32s: Vec<f32> = Vec::new();
        for a in &c.args {
            let w = match a {
                Arg::U32(v) => *v as usize,
                Arg::F32(v) => {
                    f32s.push(*v);
                    0
                }
                Arg::Obj(o) => resolve(o),
                Arg::ObjArray(v) => buf(&ptr_bytes(&v.iter().map(resolve).collect::<Vec<_>>()), 0),
                Arg::Blob(b) | Arg::InOut(b) => buf(b, 0),
                Arg::Out(len) | Arg::OutClock(len) => buf(&[], *len as usize),
                Arg::OutObjs(k) => buf(&[], *k as usize * size_of::<usize>()),
                Arg::NewObj(_) => buf(&[], size_of::<usize>()),
                Arg::OutMapped => buf(&[], size_of::<D3D11_MAPPED_SUBRESOURCE>()),
                Arg::Null => 0,
            };
            words.push(w);
        }
        let this = faces[usize::from(c.ctx)].as_raw() as usize;
        let name = c.method().name;
        // SAFETY: a context pointer, its own vtable's slot, and arguments of the method's kinds
        // pointing at live memory of the sizes the generator chose.
        let ret = unsafe {
            match (name, f32s.as_slice()) {
                ("ClearDepthStencilView", [depth]) => {
                    type F = unsafe extern "system" fn(usize, usize, u32, f32, u32);
                    let f = *(*(this as *const *const usize)).add(usize::from(c.slot));
                    std::mem::transmute::<usize, F>(f)(
                        this,
                        words[0],
                        words[1] as u32,
                        *depth,
                        words[3] as u32,
                    );
                    0
                }
                ("SetResourceMinLOD", [lod]) => {
                    type F = unsafe extern "system" fn(usize, usize, f32);
                    let f = *(*(this as *const *const usize)).add(usize::from(c.slot));
                    std::mem::transmute::<usize, F>(f)(this, words[0], *lod);
                    0
                }
                (_, []) => invoke(this, c.slot, &words),
                _ => panic!("{}: f32 arguments", c.name()),
            }
        };
        let mut line = format!("op {n} {} ", c.name());
        match c.method().ret {
            Ret::Void => line.push_str("void"),
            Ret::Hresult | Ret::U32 | Ret::F32 => {
                let _ = write!(line, "{:#010x}", ret as u32);
            }
        }
        let mut releases = Vec::new();
        for (a, &w) in c.args.iter().zip(&words) {
            let read = |len: usize| -> Vec<u8> {
                // SAFETY: w points at a live buffer of at least len bytes (mem).
                unsafe { std::slice::from_raw_parts(w as *const u8, len) }.to_vec()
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
                    // SAFETY: w points at k live pointer slots.
                    let got = unsafe { std::slice::from_raw_parts(w as *const usize, *k as usize) };
                    let shown: Vec<String> = got.iter().map(|p| name_of(&names, *p)).collect();
                    let _ = write!(line, " objs=[{}]", shown.join(" "));
                    releases.extend(got.iter().copied().filter(|p| *p != 0));
                }
                Arg::NewObj(k) => {
                    // SAFETY: w points at one live pointer slot.
                    let got = unsafe { *(w as *const usize) };
                    let old = std::mem::replace(&mut objs[*k], got);
                    names.retain(|p, _| *p != old);
                    if got != 0 {
                        names.insert(got, format!("#{k}"));
                    }
                    let _ = write!(line, " new#{k}={}", if got == 0 { "null" } else { "set" });
                    releases.push(old);
                }
                Arg::OutMapped => {
                    // SAFETY: w points at a live D3D11_MAPPED_SUBRESOURCE.
                    let m = unsafe { *(w as *const D3D11_MAPPED_SUBRESOURCE) };
                    let _ = write!(
                        line,
                        " mapped={} rp={} dp={}",
                        if m.pData.is_null() { "null" } else { "ptr" },
                        m.RowPitch,
                        m.DepthPitch
                    );
                    if ret as u32 == 0 && !m.pData.is_null() {
                        last_map = Some(m.pData as usize);
                    }
                }
                _ => {}
            }
        }
        for p in releases {
            // SAFETY: a reference the call handed us (Get*) or a slot's previous occupant.
            unsafe { release(p) };
        }
        results.push_str(&line);
        results.push('\n');
    }
    let took = t0.elapsed();
    let _ = rec(&gpu, |r| r.flush());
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
    drop(faces);
    for &o in objs.iter().rev() {
        // SAFETY: the references creation and NewObj slots gave us.
        unsafe { release(o) };
    }
    drop(imm);
    drop(d);
    crate::indirect::force(None);
    crate::indirect::force_rescue(None);
    (stream, results, took)
}

#[test]
fn w64diff_streams() {
    let Some(dir) = std::env::var_os("VMMATE_W64DIFF_OUT") else {
        eprintln!("w64diff_streams: skipped: VMMATE_W64DIFF_OUT is not set");
        return;
    };
    let _devices = crate::com::test_devices::shared();
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("output directory");
    let seeds = std::env::var("VMMATE_W64DIFF_SEEDS").unwrap_or_else(|_| "1,2,3".into());
    let ops: usize = std::env::var("VMMATE_W64DIFF_OPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4000);
    let arch = arch();
    for seed in seeds
        .split(',')
        .filter_map(|s| s.trim().parse::<u64>().ok())
    {
        let p = diffprog::generate(seed, ops);
        let (stream, results, took) = run(&p);
        let base = dir.join(format!("{arch}-{seed}"));
        std::fs::write(base.with_extension("stream"), &stream).expect("stream file");
        std::fs::write(base.with_extension("results"), &results).expect("results file");
        std::fs::write(base.with_extension("program"), p.render()).expect("program file");
        eprintln!(
            "w64diff_streams: seed {seed}: {} ops, {} stream lines, calls took {} ms",
            p.ops.len(),
            stream.lines().count(),
            took.as_millis()
        );
    }
}
