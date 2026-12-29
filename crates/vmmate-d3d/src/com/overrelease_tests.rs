//! A Release past an object's last reference (FFXV released a texture once too
//! often, and windows-core's "Object has been over-released." panic ended the game with a
//! fail-fast c0000409). A texture, a view and a buffer, each through every interface pointer
//! it answers: the last Release drops the object's contents once and keeps its shell
//! (`refs::bury`); the Releases after it return 0, count on the stats line (`over_releases`)
//! and free nothing. Windows target, run under Wine (scripts/d3d-wine-tests.py).

use super::release_tests::{device, release};
use super::*;

fn texture2d(dev: &ID3D11Device) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 64,
        Height: 64,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        ..Default::default()
    };
    let mut t = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateTexture2D(&desc, None, Some(&mut t)) }.unwrap();
    t.unwrap()
}

fn buffer(dev: &ID3D11Device) -> ID3D11Buffer {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 256,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    let mut b = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateBuffer(&desc, None, Some(&mut b)) }.unwrap();
    b.unwrap()
}

fn srv(dev: &ID3D11Device, t: &ID3D11Texture2D) -> ID3D11ShaderResourceView {
    let mut v = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateShaderResourceView(t, None, Some(&mut v)) }.unwrap();
    v.unwrap()
}

/// An object, its identity (the outer struct, as `child_release` keys it) and whether its
/// contents went.
type Made = (IUnknown, usize, Box<dyn Fn() -> bool>);

fn identity<T>(u: &IUnknown) -> usize
where
    T: ComObjectInner,
    T::Outer: std::any::Any + 'static + IUnknownImpl<Impl = T>,
{
    u.cast_object_ref::<T>().unwrap() as *const T::Outer as usize
}

fn made_texture(dev: &ID3D11Device) -> Made {
    let t = texture2d(dev);
    let w = Arc::downgrade(&t.cast_object_ref::<Texture2D>().unwrap().0);
    let u: IUnknown = t.cast().unwrap();
    let id = identity::<Texture2D>(&u);
    (u, id, Box::new(move || w.strong_count() == 0))
}

/// A view whose texture only the view keeps: the view's contents going let the texture go.
fn made_view(dev: &ID3D11Device) -> Made {
    let t = texture2d(dev);
    let w = Arc::downgrade(&t.cast_object_ref::<Texture2D>().unwrap().0);
    let v = srv(dev, &t);
    drop(t);
    assert!(w.strong_count() > 0, "the view keeps its texture");
    let u: IUnknown = v.cast().unwrap();
    let id = identity::<Srv>(&u);
    (u, id, Box::new(move || w.strong_count() == 0))
}

fn made_buffer(dev: &ID3D11Device) -> Made {
    let b = buffer(dev);
    let w = Arc::downgrade(&b.cast_object_ref::<Buffer>().unwrap().0);
    let u: IUnknown = b.cast().unwrap();
    let id = identity::<Buffer>(&u);
    (u, id, Box::new(move || w.strong_count() == 0))
}

/// Gives back the object's references but one, held through `I`, then releases through that
/// pointer: the last reference (the contents go, the shell stays), then three past it, each
/// returning 0 without a panic and counted.
fn past_the_last<I: Interface>((u, id, gone): Made, what: &str) {
    let i: I = u.cast().unwrap_or_else(|e| panic!("{what}: {e:?}"));
    drop(u);
    let p = i.into_raw() as usize;
    // SAFETY: the reference `i` held, the object's last.
    assert_eq!(unsafe { release(p) }, 0, "{what}: the last reference");
    assert!(gone(), "{what}: the contents went with the last reference");
    assert!(refs::buried(id), "{what}: the shell is kept");
    let before = crate::stats::COUNTS.over_releases.get();
    for _ in 0..3 {
        // SAFETY: none: Releases past the last reference (the point of the test); the shell
        // keeps the pointer's memory.
        assert_eq!(unsafe { release(p) }, 0, "{what}: past the last reference");
    }
    assert!(gone(), "{what}: nothing came back");
    assert!(refs::buried(id), "{what}: the shell is still kept");
    assert!(
        crate::stats::COUNTS.over_releases.get() >= before + 3,
        "{what}: counted on the stats line"
    );
}

/// The kinds' Release slots hooked as an app's first view and binds hook them.
fn hook(dev: &ID3D11Device, ctx: &ID3D11DeviceContext) {
    let t = texture2d(dev);
    let v = srv(dev, &t);
    let b = buffer(dev);
    // SAFETY: plain COM calls.
    unsafe {
        ctx.PSSetShaderResources(0, Some(&[Some(v.clone())]));
        ctx.PSSetConstantBuffers(0, Some(&[Some(b.clone())]));
        ctx.PSSetShaderResources(0, Some(&[None]));
        ctx.PSSetConstantBuffers(0, Some(&[None]));
    }
}

#[test]
fn over_release_through_every_interface() {
    let _devices = crate::com::test_devices::shared();
    assert!(
        refs::view_refs_on(),
        "textures are hooked with view references (the default)"
    );
    let (dev, ctx) = device();
    hook(&dev, &ctx);
    past_the_last::<ID3D11Texture2D>(made_texture(&dev), "texture: ID3D11Texture2D");
    past_the_last::<ID3D11Texture2D1>(made_texture(&dev), "texture: ID3D11Texture2D1");
    past_the_last::<ID3D11Resource>(made_texture(&dev), "texture: ID3D11Resource");
    past_the_last::<IDXGIResource>(made_texture(&dev), "texture: IDXGIResource");
    past_the_last::<IDXGIResource1>(made_texture(&dev), "texture: IDXGIResource1");
    past_the_last::<IDXGISurface1>(made_texture(&dev), "texture: IDXGISurface1");
    past_the_last::<ID3D10Texture2D>(made_texture(&dev), "texture: ID3D10Texture2D");
    past_the_last::<IUnknown>(made_texture(&dev), "texture: IUnknown");
    past_the_last::<ID3D11ShaderResourceView>(made_view(&dev), "view: ID3D11ShaderResourceView");
    past_the_last::<ID3D11ShaderResourceView1>(made_view(&dev), "view: ID3D11ShaderResourceView1");
    past_the_last::<ID3D11View>(made_view(&dev), "view: ID3D11View");
    past_the_last::<windows::Win32::Graphics::Direct3D10::ID3D10ShaderResourceView>(
        made_view(&dev),
        "view: ID3D10ShaderResourceView",
    );
    past_the_last::<ID3D10ShaderResourceView1>(made_view(&dev), "view: ID3D10ShaderResourceView1");
    past_the_last::<IUnknown>(made_view(&dev), "view: IUnknown");
    past_the_last::<ID3D11Buffer>(made_buffer(&dev), "buffer: ID3D11Buffer");
    past_the_last::<ID3D11Resource>(made_buffer(&dev), "buffer: ID3D11Resource");
    past_the_last::<IDXGIResource>(made_buffer(&dev), "buffer: IDXGIResource");
    past_the_last::<ID3D10Buffer>(made_buffer(&dev), "buffer: ID3D10Buffer");
    past_the_last::<IUnknown>(made_buffer(&dev), "buffer: IUnknown");
    drop((ctx, dev));
    // every shell freed once: a double free (a shell also freed by its Release) would show in
    // the heap's own check
    refs::free_graves_for_test();
    use windows::Win32::System::Memory::{GetProcessHeap, HEAP_FLAGS, HeapValidate};
    // SAFETY: no arguments; the process heap's handle.
    let heap = unsafe { GetProcessHeap() }.unwrap();
    // SAFETY: the process heap, checked whole.
    let ok = unsafe { HeapValidate(heap, HEAP_FLAGS(0), None) };
    assert!(ok.as_bool(), "the process heap is consistent");
}

/// `refs::count_word` reads each kind's count (windows-implement's layout).
#[test]
fn count_word_follows_the_object() {
    fn follows<T>(u: &IUnknown, what: &str)
    where
        T: ComObjectInner,
        T::Outer: std::any::Any + 'static + IUnknownImpl<Impl = T>,
    {
        let w = refs::count_word(u.cast_object_ref::<T>().unwrap());
        let n = w.load(Ordering::SeqCst);
        assert!(n >= 1, "{what}: a count, not a tear-off's address");
        let extra = u.clone();
        assert_eq!(w.load(Ordering::SeqCst), n + 1, "{what}: AddRef");
        drop(extra);
        assert_eq!(w.load(Ordering::SeqCst), n, "{what}: Release");
    }
    let _devices = crate::com::test_devices::shared();
    let (dev, _ctx) = device();
    let t = texture2d(&dev);
    let v = srv(&dev, &t);
    follows::<Texture2D>(&t.cast().unwrap(), "Texture2D");
    follows::<Srv>(&v.cast().unwrap(), "Srv");
    follows::<Buffer>(&buffer(&dev).cast().unwrap(), "Buffer");
}

/// Test hook: when armed, the next `refs::bury` stops after the count's last step and the
/// id's mark, before the contents drop, says so and waits until the test lets it go (at
/// most 5 s).
static BURY_ARMED: AtomicBool = AtomicBool::new(false);
static BURY_ENTERED: AtomicBool = AtomicBool::new(false);
static BURY_GO: AtomicBool = AtomicBool::new(false);

pub(super) fn pause_in_bury() {
    if !BURY_ARMED.swap(false, Ordering::SeqCst) {
        return;
    }
    BURY_ENTERED.store(true, Ordering::SeqCst);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !BURY_GO.load(Ordering::SeqCst) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// AddRef through the interface pointer's own vtable.
///
/// # Safety
/// `p` points at an object of ours (a shell included).
unsafe fn add_ref(p: usize) -> u32 {
    let p = p as *mut c_void;
    // SAFETY: per the contract.
    unsafe {
        let u = IUnknown::from_raw_borrowed(&p).expect("non-null");
        (Interface::vtable(u).AddRef)(p)
    }
}

/// While the last Release drops a texture's contents (held there by the hook),
/// another thread with a stale pointer takes the object again (AddRef) and gives it back
/// (Release). That Release finds the shell's mark and frees nothing: the contents drop once
/// and the shell is queued once. Before, its CAS 1→0 passed and the contents dropped twice.
#[test]
fn a_stale_add_ref_and_release_during_the_last_release() {
    let _devices = crate::com::test_devices::shared();
    assert!(refs::view_refs_on(), "textures hooked (the default)");
    let (dev, ctx) = device();
    hook(&dev, &ctx);
    let t = texture2d(&dev);
    let data = t.cast_object_ref::<Texture2D>().unwrap().0.clone();
    let id = identity::<Texture2D>(&t.cast().unwrap());
    let p = t.into_raw() as usize;
    let held = Arc::strong_count(&data);
    BURY_ENTERED.store(false, Ordering::SeqCst);
    BURY_GO.store(false, Ordering::SeqCst);
    BURY_ARMED.store(true, Ordering::SeqCst);
    // SAFETY: the app's last reference.
    let last = std::thread::spawn(move || unsafe { release(p) });
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !BURY_ENTERED.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < until,
            "the last Release reached bury"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    // SAFETY: a stale pointer (the point of the test): the shell keeps its memory.
    unsafe { add_ref(p) };
    // SAFETY: as above.
    let n = unsafe { release(p) };
    BURY_GO.store(true, Ordering::SeqCst);
    assert_eq!(last.join().unwrap(), 0, "the last Release");
    assert_eq!(n, 0, "the stale Release");
    assert_eq!(
        Arc::strong_count(&data),
        held - 1,
        "the contents dropped once"
    );
    assert_eq!(refs::queued(id), 1, "the shell queued once");
    // SAFETY: past the last reference, on the shell.
    assert_eq!(unsafe { release(p) }, 0, "a Release past it");
    assert_eq!(Arc::strong_count(&data), held - 1, "nothing dropped again");
}

/// A shell answers QueryInterface only for IUnknown; the keyed mutex's check
/// would read the dropped contents.
#[test]
fn a_shell_answers_only_iunknown() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    hook(&dev, &ctx);
    let (u, id, gone) = made_texture(&dev);
    let p = u.into_raw() as usize;
    // SAFETY: the last reference.
    assert_eq!(unsafe { release(p) }, 0);
    assert!(gone() && refs::buried(id));
    let pp = p as *mut c_void;
    // SAFETY: the shell's memory is kept; QueryInterface through its own vtable.
    let qi = |iid: &GUID| unsafe {
        let mut out = std::ptr::null_mut();
        let u = IUnknown::from_raw_borrowed(&pp).expect("non-null");
        let hr = (Interface::vtable(u).QueryInterface)(pp, iid, &mut out);
        (hr, out as usize)
    };
    for iid in [
        IDXGIKeyedMutex::IID,
        ID3D11Texture2D::IID,
        IDXGIResource::IID,
    ] {
        let (hr, out) = qi(&iid);
        assert_eq!(hr, E_NOINTERFACE, "{iid:?} on a shell");
        assert_eq!(out, 0);
    }
    let (hr, out) = qi(&IUnknown::IID);
    assert!(hr.is_ok() && out != 0, "IUnknown on a shell");
    // SAFETY: the reference IUnknown took, given back: the shell's again, nothing freed.
    assert_eq!(unsafe { release(out) }, 0);
    assert!(refs::buried(id) && refs::queued(id) == 1);
}

/// The kill switch: with `VMMATE_D3D_BURY=0` (in a process of its own, read once) the last
/// Release frees the object as on main, and no shell is kept.
#[test]
fn bury_off_frees_with_the_last_release() {
    if std::env::var_os("VMMATE_BURY_TEST_CHILD").is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "com::overrelease_tests::bury_off_frees_with_the_last_release",
                "--exact",
                "--test-threads=1",
            ])
            .env("VMMATE_BURY_TEST_CHILD", "1")
            .env("VMMATE_D3D_BURY", "0")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "with VMMATE_D3D_BURY=0: {}\n{stdout}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    hook(&dev, &ctx);
    for (u, id, gone) in [made_texture(&dev), made_view(&dev), made_buffer(&dev)] {
        let p = u.into_raw() as usize;
        // SAFETY: the last reference.
        assert_eq!(unsafe { release(p) }, 0);
        assert!(gone(), "freed with the last Release");
        assert!(!refs::buried(id), "no shell kept");
    }
}
