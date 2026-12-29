//! The i686 face's per-draw COM glue (VMMATE_I686_GLUE): the cached casts
//! answer exactly what the dynamic casts answer, and a Heaven-like bind-and-draw loop's cost
//! per draw, printed for both settings (scripts/d3d-wine-tests.py, linux-pregate.sh's
//! d3d_wine on x86_64 and i686).

use super::release_tests::device;
use super::*;

fn buffer(dev: &ID3D11Device, bind: D3D11_BIND_FLAG, len: u32) -> ID3D11Buffer {
    let d = D3D11_BUFFER_DESC {
        ByteWidth: len,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        ..Default::default()
    };
    let mut b = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateBuffer(&d, None, Some(&mut b)) }.unwrap();
    b.unwrap()
}

fn tex(dev: &ID3D11Device, bind: D3D11_BIND_FLAG) -> ID3D11Texture2D {
    let d = D3D11_TEXTURE2D_DESC {
        Width: 4,
        Height: 4,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateTexture2D(&d, None, Some(&mut t)) }.unwrap();
    t.unwrap()
}

fn srv(dev: &ID3D11Device) -> ID3D11ShaderResourceView {
    let mut v = None;
    // SAFETY: plain COM call.
    unsafe {
        dev.CreateShaderResourceView(&tex(dev, D3D11_BIND_SHADER_RESOURCE), None, Some(&mut v))
    }
    .unwrap();
    v.unwrap()
}

fn rtv(dev: &ID3D11Device) -> ID3D11RenderTargetView {
    let mut v = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateRenderTargetView(&tex(dev, D3D11_BIND_RENDER_TARGET), None, Some(&mut v)) }
        .unwrap();
    v.unwrap()
}

fn sampler(dev: &ID3D11Device, filter: D3D11_FILTER) -> ID3D11SamplerState {
    let d = D3D11_SAMPLER_DESC {
        Filter: filter,
        AddressU: D3D11_TEXTURE_ADDRESS_WRAP,
        AddressV: D3D11_TEXTURE_ADDRESS_WRAP,
        AddressW: D3D11_TEXTURE_ADDRESS_WRAP,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let mut s = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateSamplerState(&d, Some(&mut s)) }.unwrap();
    s.unwrap()
}

/// One material's objects: what a Heaven draw binds (2 VS and 2 PS constant buffers, 4
/// views, 2 samplers, a vertex and an index buffer).
struct Material {
    vs_cbs: [Option<ID3D11Buffer>; 2],
    ps_cbs: [Option<ID3D11Buffer>; 2],
    srvs: [Option<ID3D11ShaderResourceView>; 4],
    samplers: [Option<ID3D11SamplerState>; 2],
    vb: Option<ID3D11Buffer>,
    ib: ID3D11Buffer,
}

fn material(dev: &ID3D11Device) -> Material {
    let cb = || Some(buffer(dev, D3D11_BIND_CONSTANT_BUFFER, 256));
    Material {
        vs_cbs: [cb(), cb()],
        ps_cbs: [cb(), cb()],
        srvs: [
            Some(srv(dev)),
            Some(srv(dev)),
            Some(srv(dev)),
            Some(srv(dev)),
        ],
        samplers: [
            Some(sampler(dev, D3D11_FILTER_MIN_MAG_MIP_LINEAR)),
            Some(sampler(dev, D3D11_FILTER_MIN_MAG_MIP_POINT)),
        ],
        vb: Some(buffer(dev, D3D11_BIND_VERTEX_BUFFER, 4096)),
        ib: buffer(dev, D3D11_BIND_INDEX_BUFFER, 4096),
    }
}

/// One draw's binds of `m` (and the draw itself when `draw`).
fn bind_and_draw(ctx: &ID3D11DeviceContext, m: &Material, draw: bool) {
    // SAFETY: plain COM calls with live objects.
    unsafe {
        ctx.VSSetConstantBuffers(0, Some(&m.vs_cbs));
        ctx.PSSetConstantBuffers(0, Some(&m.ps_cbs));
        ctx.PSSetShaderResources(0, Some(&m.srvs));
        ctx.PSSetSamplers(0, Some(&m.samplers));
        ctx.IASetVertexBuffers(0, 1, Some(&m.vb), Some(&32), Some(&0));
        ctx.IASetIndexBuffer(&m.ib, DXGI_FORMAT_R16_UINT, 0);
        if draw {
            ctx.DrawIndexed(36, 0, 0);
        }
    }
}

/// Nanoseconds per iteration of `f` over `n` iterations (after a warm-up).
fn ns_per(n: u32, mut f: impl FnMut(u32)) -> f64 {
    for i in 0..n / 10 {
        f(i);
    }
    let t = std::time::Instant::now();
    for i in 0..n {
        f(i);
    }
    t.elapsed().as_nanos() as f64 / f64::from(n)
}

/// `f` with the cached casts off, then on again.
fn off<R>(f: impl FnOnce() -> R) -> R {
    fastcast::set_for_test(false);
    let r = f();
    fastcast::set_for_test(true);
    r
}

fn addr<T>(o: Option<&T>) -> usize {
    o.map_or(0, |o| o as *const T as usize)
}

/// The cached casts answer what the dynamic casts answer, for the bindable kinds through
/// every interface the objects are reached by, for objects of other kinds and for an app's
/// own object (never recorded: its vtable is outside this image).
#[test]
fn cached_casts_match_the_dynamic_casts() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let m = material(&dev);
    let r = rtv(&dev);
    let t = tex(&dev, D3D11_BIND_SHADER_RESOURCE);
    let b = m.vb.clone().unwrap();
    let res: ID3D11Resource = b.cast().unwrap();
    let dxgi: IDXGIResource = b.cast().unwrap();
    let unk: IUnknown = b.cast().unwrap();
    #[implement(ID3D11DeviceChild)]
    struct Foreign;
    impl ID3D11DeviceChild_Impl for Foreign_Impl {
        fn GetDevice(&self, _: OutRef<ID3D11Device>) {}
        fn GetPrivateData(&self, _: *const GUID, _: *mut u32, _: *mut c_void) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn SetPrivateData(&self, _: *const GUID, _: u32, _: *const c_void) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn SetPrivateDataInterface(&self, _: *const GUID, _: Ref<IUnknown>) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
    }
    let foreign: ID3D11DeviceChild = Foreign.into();
    let mut ptrs: Vec<usize> = vec![
        b.as_raw() as usize,
        res.as_raw() as usize,
        dxgi.as_raw() as usize,
        unk.as_raw() as usize,
        m.ib.as_raw() as usize,
        r.as_raw() as usize,
        t.as_raw() as usize,
        dev.as_raw() as usize,
        ctx.as_raw() as usize,
        foreign.as_raw() as usize,
    ];
    ptrs.extend(m.srvs.iter().flatten().map(|v| v.as_raw() as usize));
    ptrs.extend(m.samplers.iter().flatten().map(|v| v.as_raw() as usize));
    fastcast::set_for_test(true);
    fastcast::prepare();
    for round in 0..3 {
        for &p in &ptrs {
            let want = off(|| {
                (
                    addr(fastcast::slow::<Buffer>(p)),
                    addr(fastcast::slow::<Srv>(p)),
                    addr(fastcast::slow::<Rtv>(p)),
                    addr(fastcast::slow::<SamplerState>(p)),
                    addr(fastcast::slow::<Texture2D>(p)),
                    refs::bindable_id(p),
                    refs::identity(p),
                )
            });
            let got = (
                addr(fastcast::object::<Buffer>(p)),
                addr(fastcast::object::<Srv>(p)),
                addr(fastcast::object::<Rtv>(p)),
                addr(fastcast::object::<SamplerState>(p)),
                addr(fastcast::object::<Texture2D>(p)),
                refs::bindable_id(p),
                refs::identity(p),
            );
            assert_eq!(got, want, "round {round}, pointer {p:#x}");
        }
    }
    assert!(
        fastcast::lookup(b.as_raw() as usize).is_some(),
        "our buffer is recorded"
    );
    // an overlay's way: the object's vtable pointer replaced by a copy in its own memory
    // (outside this image): cast dynamically, never recorded
    let hooked = buffer(&dev, D3D11_BIND_VERTEX_BUFFER, 64);
    let p = hooked.as_raw() as usize;
    // SAFETY: the first word of a live interface pointer is its vtable; the copy holds the
    // same functions (the vtable's 3 + 4 + 3 + 1 slots: IUnknown, ID3D11DeviceChild,
    // ID3D11Resource and ID3D11Buffer), and the original goes back before the buffer is used.
    unsafe {
        let orig = *(p as *const *const usize);
        let copy: Vec<usize> = (0..11).map(|i| *orig.add(i)).collect();
        *(p as *mut *const usize) = copy.as_ptr();
        let want = off(|| addr(fastcast::slow::<Buffer>(p)));
        assert_ne!(want, 0);
        assert_eq!(addr(fastcast::object::<Buffer>(p)), want);
        assert_eq!(refs::bindable_id(p), want);
        assert!(
            fastcast::lookup(p).is_none(),
            "a vtable outside the image is never recorded"
        );
        *(p as *mut *const usize) = orig;
    }
    // the weak-reference tear-off (IWeakReferenceSource) forwards the dynamic cast from its
    // own allocation: of two objects, each resolves to itself, and neither is recorded
    const WEAK_SOURCE: GUID = GUID::from_u128(0x00000038_0000_0000_c000_000000000046);
    let (b1, b2) = (
        buffer(&dev, D3D11_BIND_VERTEX_BUFFER, 64),
        buffer(&dev, D3D11_BIND_VERTEX_BUFFER, 64),
    );
    for _ in 0..2 {
        for bb in [&b1, &b2] {
            let mut w = std::ptr::null_mut();
            // SAFETY: plain QueryInterface; the reference is released below.
            unsafe { bb.query(&WEAK_SOURCE, &mut w) }.unwrap();
            let p = w as usize;
            let want = off(|| addr(fastcast::slow::<Buffer>(p)));
            assert_eq!(want, addr(fastcast::slow::<Buffer>(bb.as_raw() as usize)));
            assert_eq!(addr(fastcast::object::<Buffer>(p)), want);
            assert_eq!(refs::bindable_id(p), want);
            assert!(
                fastcast::lookup(p).is_none(),
                "a tear-off is never recorded"
            );
            // SAFETY: the reference the query took.
            drop(unsafe { IUnknown::from_raw(w) });
        }
    }
    fastcast::clear_for_test();
}

/// The app-visible count of `i` (its Release's answer after an AddRef of our own).
fn visible<I: Interface>(i: &I) -> u32 {
    // SAFETY: the clone's reference, given back through the interface's own (hooked) slot.
    unsafe { super::release_tests::release(i.clone().into_raw() as usize) }
}

/// Batched tally changes (VMMATE_D3D_TALLY_BATCH) against app releases on another thread:
/// the render thread binds two materials alternately plus a buffer the other thread owns
/// and drops while it is bound (a release-decision candidate), the other thread AddRefs
/// and Releases bound objects meanwhile. Afterwards every object's app-visible count is
/// exactly the test's own references (run with the casts cached and not, batched and not).
#[test]
fn batched_tally_against_app_releases_on_another_thread() {
    let _devices = crate::com::test_devices::shared();
    // a last reference freed under the tally's lock hangs: fail, not hang
    struct Done(std::sync::Arc<AtomicBool>);
    impl Drop for Done {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let done = Done(Default::default());
    {
        let done = done.0.clone();
        std::thread::spawn(move || {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !done.load(Ordering::SeqCst) {
                if std::time::Instant::now() > until {
                    eprintln!(
                        "batched_tally_against_app_releases_on_another_thread: hung for 60 s"
                    );
                    std::process::abort();
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });
    }
    for (glue, batch) in [(false, true), (true, true), (true, false)] {
        fastcast::set_for_test(glue);
        fastcast::prepare();
        refs::set_batch_for_test(Some(batch));
        let (dev, ctx) = device();
        let (a, b) = (material(&dev), material(&dev));
        let shared: std::sync::Arc<Mutex<Option<ID3D11Buffer>>> = Default::default();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let other = {
            let (shared, stop, dev) = (shared.clone(), stop.clone(), SendCom(dev.clone()));
            let objs: Vec<SendCom<IUnknown>> = [&a, &b]
                .iter()
                .flat_map(|m| {
                    m.vs_cbs
                        .iter()
                        .chain(&m.ps_cbs)
                        .flatten()
                        .map(|x| x.cast::<IUnknown>().unwrap())
                        .chain(m.srvs.iter().flatten().map(|x| x.cast().unwrap()))
                        .collect::<Vec<_>>()
                })
                .map(SendCom)
                .collect();
            std::thread::spawn(move || {
                // the app's releases on this thread see the render thread's setting
                fastcast::set_for_test(glue);
                // decisions made mid-race skip the walk (checked after the join, below)
                super::NO_CROSS_CHECK.with(|c| c.set(true));
                let dev = &dev.0;
                let mut i = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    drop(objs[i % objs.len()].0.clone());
                    if i.is_multiple_of(64) {
                        // a new buffer for the render thread; the old one goes with our
                        // reference while it may still be bound there
                        let n = buffer(dev, D3D11_BIND_CONSTANT_BUFFER, 256);
                        drop(shared.lock().unwrap().replace(n));
                    }
                    i += 1;
                }
            })
        };
        super::NO_CROSS_CHECK.with(|c| c.set(true));
        for i in 0..20_000u32 {
            let m = if i & 1 == 0 { &a } else { &b };
            bind_and_draw(&ctx, m, i % 8 == 0);
            let s = shared.lock().unwrap().clone();
            // SAFETY: plain COM call.
            unsafe { ctx.VSSetConstantBuffers(5, Some(&[s])) };
        }
        stop.store(true, Ordering::Relaxed);
        other.join().unwrap();
        // The cross-check walk (candidates in slots against every slot) is exact only with
        // no bind or release in flight on another thread: a decision the other thread made
        // mid-race found 0 against 1 (gate 115-1). It checks the state the race left
        // instead, with nothing moving: the last buffer bound and the app's last reference
        // given back (a candidate, its nudge deciding), then the device's own decision.
        super::NO_CROSS_CHECK.with(|c| c.set(false));
        let last = shared.lock().unwrap().take().unwrap();
        // SAFETY: plain COM call.
        unsafe { ctx.VSSetConstantBuffers(5, Some(&[Some(last.clone())])) };
        drop(last);
        drop(dev.clone());
        let mut bound = [None];
        // SAFETY: plain COM call.
        unsafe { ctx.VSGetConstantBuffers(5, Some(&mut bound)) };
        let last = bound[0].take().unwrap();
        // SAFETY: plain COM call.
        unsafe { ctx.ClearState() };
        assert_eq!(visible(&last), 1, "glue {glue} batch {batch}");
        for m in [&a, &b] {
            for x in m.vs_cbs.iter().chain(&m.ps_cbs).flatten() {
                assert_eq!(visible(x), 1, "glue {glue} batch {batch}");
            }
            for x in m.srvs.iter().flatten() {
                assert_eq!(visible(x), 1, "glue {glue} batch {batch}");
            }
            assert_eq!(visible(&m.ib), 1, "glue {glue} batch {batch}");
        }
    }
    fastcast::clear_for_test();
    refs::set_batch_for_test(None);
}

/// A Heaven-like draw loop (two materials alternating, so every slot changes on every draw;
/// then one material rebound unchanged), the per-draw cost printed for both settings.
/// Bounded loosely: the numbers are for comparison (VMMATE_I686_GLUE=0 against 1).
#[test]
fn draw_loop_cost_per_draw() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let (a, b) = (material(&dev), material(&dev));
    // kept, as apps keep their render targets (a bound object the app released is a
    // release-decision candidate, which every unbind then looks up)
    let target = rtv(&dev);
    // SAFETY: plain COM call.
    unsafe { ctx.OMSetRenderTargets(Some(&[Some(target.clone())]), None) };
    let n = std::env::var("VMM_GLUE_DRAWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000u32);
    let rounds = std::env::var("VMM_GLUE_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1u32);
    // VMM_GLUE_MODE=0 or 1: that setting alone (a counter run's arm)
    let modes: &[bool] = match std::env::var("VMM_GLUE_MODE").as_deref() {
        Ok("0") => &[false],
        Ok("1") => &[true],
        _ => &[false, true],
    };
    let mut lines = Vec::new();
    for round in 0..rounds {
        for &on in modes {
            // one setting alone: the process's (no thread-local read on the measured path)
            if modes.len() == 1 {
                fastcast::set_process_for_test(on);
            } else {
                fastcast::set_for_test(on);
            }
            fastcast::prepare();
            // VMM_GLUE_LOOP=alt, same or binds: that loop alone (the others report 0)
            let only = std::env::var("VMM_GLUE_LOOP").ok();
            let run = |name: &str, f: &dyn Fn(u32)| {
                if only.as_deref().is_none_or(|o| o == name) {
                    ns_per(n, f)
                } else {
                    0.0
                }
            };
            let alt = run("alt", &|i| {
                bind_and_draw(&ctx, if i & 1 == 0 { &a } else { &b }, true)
            });
            let same = run("same", &|_| bind_and_draw(&ctx, &a, true));
            let binds = run("binds", &|i| {
                bind_and_draw(&ctx, if i & 1 == 0 { &a } else { &b }, false)
            });
            lines.push(format!(
                "glue_tests: round {round} VMMATE_I686_GLUE={}: {alt:.0} ns per draw (materials \
                 alternating), {same:.0} ns (unchanged), {binds:.0} ns (binds only, alternating)",
                u8::from(on)
            ));
            assert!(alt < 1e6, "{alt} ns per draw");
        }
    }
    fastcast::clear_for_test();
    // SAFETY: plain COM call.
    unsafe { ctx.ClearState() };
    for l in lines {
        eprintln!("{l}");
    }
}
