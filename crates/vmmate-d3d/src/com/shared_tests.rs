//! Shared textures between two devices under Wine (scripts/d3d-wine-tests.py), the pattern
//! Office's ribbon uses: a keyed-mutex texture made on one device, opened
//! on a second, written on one and read on the other with the keyed mutex handing it over.

use super::release_tests::device;
use super::*;

const W: u32 = 64;
const H: u32 = 32;

fn tex(d: &ID3D11Device, misc: u32) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: W,
        Height: H,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: misc,
    };
    let mut t = None;
    // SAFETY: valid description and out pointer.
    unsafe { d.CreateTexture2D(&desc, None, Some(&mut t)) }.expect("texture");
    t.expect("texture")
}

/// Pixel (0, 0) and (W-1, H-1) of `t` (B8G8R8A8), through a staging copy on `d`.
fn corners(d: &ID3D11Device, c: &ID3D11DeviceContext, t: &ID3D11Texture2D) -> [u32; 2] {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: W,
        Height: H,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut s = None;
    // SAFETY: valid description; the map is read within its pitch and released.
    unsafe {
        d.CreateTexture2D(&desc, None, Some(&mut s))
            .expect("staging");
        let s = s.expect("staging");
        c.CopyResource(&s, t);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        c.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("map");
        let p = m.pData as *const u8;
        let first = (p as *const u32).read_unaligned();
        let last = (p.add((H - 1) as usize * m.RowPitch as usize + (W - 1) as usize * 4)
            as *const u32)
            .read_unaligned();
        c.Unmap(&s, 0);
        [first, last]
    }
}

fn clear(d: &ID3D11Device, c: &ID3D11DeviceContext, t: &ID3D11Texture2D, rgba: [f32; 4]) {
    let mut rtv = None;
    // SAFETY: a render-target texture of this device.
    unsafe {
        d.CreateRenderTargetView(t, None, Some(&mut rtv))
            .expect("rtv");
        c.ClearRenderTargetView(&rtv.expect("rtv"), &rgba);
    }
}

fn open(d: &ID3D11Device, h: HANDLE) -> windows_core::Result<ID3D11Texture2D> {
    let mut t: Option<ID3D11Texture2D> = None;
    // SAFETY: out pointer for the interface asked for.
    unsafe { d.OpenSharedResource(h, &mut t) }?;
    t.ok_or_else(|| E_POINTER.into())
}

#[test]
fn a_keyed_mutex_texture_hands_its_contents_to_another_device() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("a_keyed_mutex_texture_hands_its_contents_to_another_device") {
        return;
    }
    let (a, ca) = device();
    let (b, cb) = device();
    let ta = tex(&a, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32);
    // SAFETY: plain COM calls on live objects.
    unsafe {
        let h = ta
            .cast::<IDXGIResource>()
            .unwrap()
            .GetSharedHandle()
            .unwrap();
        assert!(
            !h.is_invalid() && !h.0.is_null(),
            "a shared texture has a handle"
        );
        let ka: IDXGIKeyedMutex = ta.cast().expect("keyed mutex on A");
        let tb = open(&b, h).expect("OpenSharedResource on B");
        let kb: IDXGIKeyedMutex = tb.cast().expect("keyed mutex on B");
        let mut db = D3D11_TEXTURE2D_DESC::default();
        tb.GetDesc(&mut db);
        assert_eq!(
            (db.Width, db.Height, db.Format),
            (W, H, DXGI_FORMAT_B8G8R8A8_UNORM)
        );
        // A writes (key 0 at creation), hands it to B with key 1
        ka.AcquireSync(0, 1000).expect("A acquires 0");
        clear(&a, &ca, &ta, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(
            // (the raw call: windows-rs turns the success code WAIT_TIMEOUT into Ok)
            (Interface::vtable(&kb).AcquireSync)(kb.as_raw(), 1, 0),
            HRESULT(0x102),
            "A holds it"
        );
        ka.ReleaseSync(1).expect("A releases 1");
        kb.AcquireSync(1, 1000).expect("B acquires 1");
        // B8G8R8A8: red is byte 2
        assert_eq!(corners(&b, &cb, &tb), [0xffff_0000; 2], "B sees A's clear");
        // B writes, hands it back
        clear(&b, &cb, &tb, [0.0, 0.0, 1.0, 1.0]);
        kb.ReleaseSync(0).expect("B releases 0");
        ka.AcquireSync(0, 1000).expect("A acquires 0 again");
        assert_eq!(corners(&a, &ca, &ta), [0xff00_00ff; 2], "A sees B's clear");
        ka.ReleaseSync(0).unwrap();
        assert!(kb.ReleaseSync(0).is_err(), "B does not hold it");
    }
}

#[test]
fn plain_textures_have_no_keyed_mutex_and_no_handle() {
    let _devices = crate::com::test_devices::shared();
    let _executor =
        crate::com::executor_or_stand_in("plain_textures_have_no_keyed_mutex_and_no_handle");
    let (a, _) = device();
    let t = tex(&a, 0);
    assert!(
        t.cast::<IDXGIKeyedMutex>().is_err(),
        "E_NOINTERFACE as on Windows"
    );
    assert!(
        t.cast::<IDXGISurface1>()
            .unwrap()
            .cast::<IDXGIKeyedMutex>()
            .is_err()
    );
    // SAFETY: plain COM call.
    let h = unsafe { t.cast::<IDXGIResource>().unwrap().GetSharedHandle() }.unwrap();
    assert!(h.0.is_null());
    // a MISC_SHARED texture has a handle but no keyed mutex
    let s = tex(&a, D3D11_RESOURCE_MISC_SHARED.0 as u32);
    // SAFETY: plain COM call.
    let h = unsafe { s.cast::<IDXGIResource>().unwrap().GetSharedHandle() }.unwrap();
    assert!(!h.0.is_null());
    assert!(s.cast::<IDXGIKeyedMutex>().is_err());
    let (b, _) = device();
    assert!(open(&b, h).is_ok(), "opened by another device");
    assert!(
        open(&b, HANDLE(0x1234 as *mut c_void)).is_err(),
        "not a shared handle"
    );
}

/// Office's software mode (DisableHardwareAcceleration=1) draws parts of a window on the CPU
/// into a CPU-write staging texture, a dirty part at a time, and copies it into the swap
/// chain's buffer: Map(WRITE) keeps what the texture held (D3D11), so a partial write
/// leaves the rest as it was, through ID3D11DeviceContext::Map and IDXGISurface::Map.
#[test]
fn partial_writes_into_a_mapped_staging_texture_keep_the_rest() {
    let _devices = crate::com::test_devices::shared();
    let (d, c) = device();
    for via_surface in [false, true] {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: W,
            Height: H,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
        };
        let mut s = None;
        // SAFETY: plain COM calls; mapped rows written within the pitch, before Unmap.
        unsafe {
            d.CreateTexture2D(&desc, None, Some(&mut s))
                .expect("staging");
            let s = s.expect("staging");
            let write = |row: Option<u32>, px: u32| {
                let (p, pitch) = if via_surface {
                    let sf: IDXGISurface = s.cast().unwrap();
                    let mut r = DXGI_MAPPED_RECT::default();
                    sf.Map(&mut r, DXGI_MAP_WRITE).expect("surface map");
                    (r.pBits, r.Pitch as usize)
                } else {
                    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                    c.Map(&s, 0, D3D11_MAP_WRITE, 0, Some(&mut m)).expect("map");
                    (m.pData as *mut u8, m.RowPitch as usize)
                };
                for y in 0..H {
                    if row.is_none_or(|r| r == y) {
                        let q = p.add(y as usize * pitch) as *mut u32;
                        for x in 0..W as usize {
                            q.add(x).write_unaligned(px);
                        }
                    }
                }
                if via_surface {
                    s.cast::<IDXGISurface>().unwrap().Unmap().unwrap();
                } else {
                    c.Unmap(&s, 0);
                }
            };
            write(None, 0xffff_ffff); // all white
            let t = tex(&d, 0);
            c.CopyResource(&t, &s);
            assert_eq!(corners(&d, &c, &t), [0xffff_ffff; 2], "whole write");
            write(Some(0), 0xff00_ff00); // the first row green, the rest kept
            c.CopyResource(&t, &s);
            assert_eq!(
                corners(&d, &c, &t),
                [0xff00_ff00, 0xffff_ffff],
                "partial write keeps the rest (surface map: {via_surface})"
            );
        }
    }
}

/// AcquireSync twice on one object is DXGI_ERROR_INVALID_CALL (no self-deadlock), a second
/// ReleaseSync too; a SHARED_NTHANDLE texture has no legacy handle; a texture whose creator
/// is gone cannot be opened.
#[test]
fn keyed_mutex_misuse_and_dead_shares_fail() {
    let _devices = crate::com::test_devices::shared();
    let (a, _) = device();
    let (b, _) = device();
    let t = tex(&a, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32);
    let k: IDXGIKeyedMutex = t.cast().unwrap();
    // SAFETY: plain COM calls on live objects.
    unsafe {
        k.AcquireSync(0, 0).expect("acquire");
        assert_eq!(
            k.AcquireSync(0, 0).unwrap_err().code(),
            DXGI_ERROR_INVALID_CALL,
            "already held by this object"
        );
        k.ReleaseSync(0).expect("release");
        assert!(k.ReleaseSync(0).is_err(), "released once");
        let nt = tex(
            &a,
            (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                as u32,
        );
        assert!(
            nt.cast::<IDXGIResource>()
                .unwrap()
                .GetSharedHandle()
                .is_err(),
            "NT-handle textures are shared with CreateSharedHandle"
        );
        let h = t
            .cast::<IDXGIResource>()
            .unwrap()
            .GetSharedHandle()
            .unwrap();
        drop(k);
        drop(t);
        assert!(open(&b, h).is_err(), "creator gone");
    }
}

fn open1(d: &ID3D11Device, h: HANDLE) -> windows_core::Result<ID3D11Texture2D> {
    let d1: ID3D11Device1 = d.cast()?;
    // SAFETY: out pointer for the interface asked for.
    unsafe { d1.OpenSharedResource1(h) }
}

/// Chromium's D3D shared images (GOG GALAXY's QtWebEngine): a SHARED | SHARED_NTHANDLE texture,
/// IDXGIResource1::CreateSharedHandle, OpenSharedResource1 on another device of the process,
/// and the named variant.
#[test]
fn nt_handles_open_on_another_device() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("nt_handles_open_on_another_device") {
        return;
    }
    use windows::Win32::Foundation::CloseHandle;
    let (a, ca) = device();
    let (b, cb) = device();
    let nt = (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32;
    let ta = tex(&a, nt);
    let r1: IDXGIResource1 = ta.cast().expect("IDXGIResource1 on a texture");
    // SAFETY: plain COM calls on live objects; handles closed after use.
    unsafe {
        assert!(
            ta.cast::<IDXGIResource>()
                .unwrap()
                .GetSharedHandle()
                .is_err(),
            "no legacy handle for an NT-handle texture"
        );
        let h = r1
            .CreateSharedHandle(None, 0x8000_0001, PCWSTR::null())
            .expect("NT handle");
        let tb = open1(&b, h).expect("OpenSharedResource1 on B");
        let _ = CloseHandle(h);
        clear(&a, &ca, &ta, [0.0, 1.0, 0.0, 1.0]);
        ca.Flush();
        assert_eq!(corners(&b, &cb, &tb), [0xff00_ff00; 2], "B sees A's clear");
        let name = windows::core::w!("Local\\vmm-shared-test");
        let hn = r1
            .CreateSharedHandle(None, 0x8000_0001, name)
            .expect("named handle");
        let t: ID3D11Texture2D = b
            .cast::<ID3D11Device1>()
            .unwrap()
            .OpenSharedResourceByName(name, 0x8000_0001)
            .expect("OpenSharedResourceByName");
        let mut dt = D3D11_TEXTURE2D_DESC::default();
        t.GetDesc(&mut dt);
        assert_eq!((dt.Width, dt.Height), (W, H));
        assert!(
            r1.CreateSharedHandle(None, 0x8000_0001, name).is_err(),
            "a taken name is DXGI_ERROR_NAME_ALREADY_EXISTS"
        );
        let _ = CloseHandle(hn);
        // a legacy-shared texture has no NT handle; an unrelated handle opens nothing
        let legacy = tex(&a, D3D11_RESOURCE_MISC_SHARED.0 as u32);
        assert!(
            legacy
                .cast::<IDXGIResource1>()
                .unwrap()
                .CreateSharedHandle(None, 0, PCWSTR::null())
                .is_err()
        );
        let ev =
            windows::Win32::System::Threading::CreateEventW(None, false, false, PCWSTR::null())
                .unwrap();
        assert!(open1(&b, ev).is_err(), "not a shared-texture section");
        let _ = CloseHandle(ev);
    }
}

/// A section holding `rec` (what CreateSharedHandle makes), for forged and stale records.
fn section(rec: &[u8]) -> HANDLE {
    use windows::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
    };
    // SAFETY: an anonymous section of rec.len() bytes, written through a view unmapped after.
    unsafe {
        let h = CreateFileMappingW(
            windows::Win32::Foundation::INVALID_HANDLE_VALUE,
            None,
            PAGE_READWRITE,
            0,
            rec.len() as u32,
            PCWSTR::null(),
        )
        .expect("section");
        let v = MapViewOfFile(h, FILE_MAP_WRITE, 0, 0, rec.len());
        assert!(!v.Value.is_null());
        std::ptr::copy_nonoverlapping(rec.as_ptr(), v.Value as *mut u8, rec.len());
        let _ = UnmapViewOfFile(v);
        h
    }
}

/// The record of NT handle `h`.
fn record_of(h: HANDLE) -> shared::Record {
    use windows::Win32::System::Memory::{FILE_MAP_READ, MapViewOfFile, UnmapViewOfFile};
    // SAFETY: a read-only view of the record, unmapped after the copy.
    unsafe {
        let v = MapViewOfFile(h, FILE_MAP_READ, 0, 0, shared::RECORD_LEN);
        assert!(!v.Value.is_null());
        let b = std::slice::from_raw_parts(v.Value as *const u8, shared::RECORD_LEN).to_vec();
        let _ = UnmapViewOfFile(v);
        shared::Record::parse(&b).expect("our record")
    }
}

/// A stale NT handle (its share released, or a record naming another serial or another
/// process) opens nothing, even where the legacy handle value is live.
#[test]
fn stale_and_forged_nt_handles_open_nothing() {
    let _devices = crate::com::test_devices::shared();
    // the creator's release frees the texture only without keep-alive (on since the all-on
    // build; its open-after-release answer is the keep-alive tests' below)
    shared::test_switch::KEEPALIVE.with(|c| c.set(Some(false)));
    let _keep = KeepaliveReset;
    let _executor = crate::com::executor_or_stand_in("stale_and_forged_nt_handles_open_nothing");
    use windows::Win32::Foundation::CloseHandle;
    let (a, _ca) = device();
    let (b, _cb) = device();
    let nt = (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32;
    // SAFETY: plain COM calls on live objects; handles closed after use.
    unsafe {
        let ta = tex(&a, nt);
        let h = ta
            .cast::<IDXGIResource1>()
            .unwrap()
            .CreateSharedHandle(None, 0x8000_0001, PCWSTR::null())
            .expect("NT handle");
        let r = record_of(h);
        assert_eq!(r.pid, std::process::id());
        assert_eq!(r.kind, shared::Kind::Texture);
        let good = section(&r.to_bytes());
        assert!(open1(&b, good).is_ok(), "a copy of the real record opens");
        let stale = section(
            &shared::Record {
                serial: r.serial.wrapping_add(1),
                ..r
            }
            .to_bytes(),
        );
        assert!(
            open1(&b, stale).is_err(),
            "another serial over a live legacy handle"
        );
        let foreign = section(
            &shared::Record {
                pid: r.pid ^ 0x40,
                ..r
            }
            .to_bytes(),
        );
        assert!(open1(&b, foreign).is_err(), "a forged foreign pid");
        let reused_pid = section(
            &shared::Record {
                nonce: r.nonce ^ 1,
                ..r
            }
            .to_bytes(),
        );
        assert!(
            open1(&b, reused_pid).is_err(),
            "our pid, another process's nonce"
        );
        let as_fence = section(
            &shared::Record {
                kind: shared::Kind::Fence,
                ..r
            }
            .to_bytes(),
        );
        assert!(open1(&b, as_fence).is_err(), "a fence record");
        drop(ta);
        assert!(open1(&b, h).is_err(), "open after the creator's release");
        for x in [h, good, stale, foreign, reused_pid, as_fence] {
            let _ = CloseHandle(x);
        }
    }
}

#[test]
fn nt_handle_records_round_trip() {
    let _devices = crate::com::test_devices::shared();
    let rec = shared::Record {
        pid: 0x1234,
        serial: 7,
        legacy: 0x4abc_0006,
        kind: shared::Kind::Texture,
        nonce: 0xdead_beef,
    };
    let r = rec.to_bytes();
    assert_eq!(&r[..8], b"VMMSHT03");
    assert_eq!(shared::Record::parse(&r), Some(rec));
    let fence = shared::Record::ours(shared::Kind::Fence, 9, 0);
    assert_eq!(shared::Record::parse(&fence.to_bytes()), Some(fence));
    assert!(fence.is_ours() && !rec.is_ours());
    assert_ne!(shared::nonce(), 0);
    let mut bad = r;
    bad[0] = b'X';
    assert_eq!(shared::Record::parse(&bad), None);
    let mut old = r;
    old[..8].copy_from_slice(b"VMMSHT02");
    assert_eq!(shared::Record::parse(&old), None, "the previous layout");
    let mut kind = r;
    kind[24] = 3;
    assert_eq!(shared::Record::parse(&kind), None, "an unknown kind");
    let mut reserved = r;
    reserved[26] = 1;
    assert_eq!(shared::Record::parse(&reserved), None, "reserved bytes set");
    assert_eq!(shared::Record::parse(&r[..shared::RECORD_LEN - 1]), None);
}

// ---- shared fences (VMMATE_D3D_SHARED_FENCE=1) and NT-handle keep-alive (VMMATE_D3D_NT_KEEPALIVE=1)

const GENERIC_ALL: u32 = 0x1000_0000;

/// Gives this test thread's keep-alive switch back to the environment's.
struct KeepaliveReset;
impl Drop for KeepaliveReset {
    fn drop(&mut self) {
        shared::test_switch::KEEPALIVE.with(|c| c.set(None));
    }
}

/// Sets this test thread's switches (`shared::test_switch`).
fn switches(fence: bool, keepalive: bool) {
    shared::test_switch::FENCE.with(|c| c.set(Some(fence)));
    shared::test_switch::KEEPALIVE.with(|c| c.set(Some(keepalive)));
}

fn fence11(d: &ID3D11Device, flags: D3D11_FENCE_FLAG) -> windows_core::Result<ID3D11Fence> {
    let d5: ID3D11Device5 = d.cast().expect("ID3D11Device5");
    let mut f: Option<ID3D11Fence> = None;
    // SAFETY: a plain creation call with a valid out pointer.
    unsafe { d5.CreateFence(0, flags, &mut f) }?;
    Ok(f.expect("fence"))
}

fn open_fence11(d: &ID3D11Device, h: HANDLE) -> windows_core::Result<ID3D11Fence> {
    let d5: ID3D11Device5 = d.cast().expect("ID3D11Device5");
    let mut f: Option<ID3D11Fence> = None;
    // SAFETY: a plain open call with a valid out pointer.
    unsafe { d5.OpenSharedFence(h, &mut f) }?;
    Ok(f.expect("fence"))
}

fn device12() -> windows::Win32::Graphics::Direct3D12::ID3D12Device {
    super::d3d12::D12Device::create(None).expect("our D3D12 device")
}

/// ID3D12Device::OpenSharedHandle as a D3D12 fence.
fn open12(
    d: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    h: HANDLE,
) -> windows_core::Result<windows::Win32::Graphics::Direct3D12::ID3D12Fence> {
    let mut f = None;
    // SAFETY: a plain open call with a valid out pointer.
    unsafe { d.OpenSharedHandle(h, &mut f) }?;
    Ok(f.expect("fence"))
}

/// Waits (at most 10 s) until `set` registered an event that the fence then sets.
fn reached(set: impl FnOnce(HANDLE) -> windows_core::Result<()>) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    // SAFETY: an event of ours, closed after the wait.
    unsafe {
        let e = CreateEventW(None, true, false, PCWSTR::null()).expect("event");
        set(e).expect("SetEventOnCompletion");
        let ok = WaitForSingleObject(e, 10_000).0 == 0;
        let _ = CloseHandle(e);
        ok
    }
}

/// Whether the adapter of `d` reports monitored fences (Chromium's D3DSharedFence::IsSupported).
fn monitored_fences(d: &ID3D11Device) -> bool {
    // SAFETY: plain COM calls on live objects.
    unsafe {
        let a: IDXGIAdapter4 = d
            .cast::<IDXGIDevice>()
            .unwrap()
            .GetAdapter()
            .unwrap()
            .cast()
            .expect("IDXGIAdapter4");
        a.GetDesc3().unwrap().Flags.0 & DXGI_ADAPTER_FLAG3_SUPPORT_MONITORED_FENCES.0 != 0
    }
}

/// Switch off: shared fences are refused as before (D3D11 E_INVALIDARG, D3D12 not implemented).
#[test]
fn shared_fences_off_answer_as_before() {
    let _devices = crate::com::test_devices::shared();
    use windows::Win32::Graphics::Direct3D12::*;
    switches(false, false);
    let (a, _ca) = device();
    assert!(!monitored_fences(&a));
    assert_eq!(
        fence11(&a, D3D11_FENCE_FLAG_SHARED).unwrap_err().code(),
        E_INVALIDARG
    );
    let d12 = device12();
    // SAFETY: plain COM calls on live objects.
    unsafe {
        let f: ID3D12Fence = d12.CreateFence(0, D3D12_FENCE_FLAG_SHARED).expect("fence");
        assert_eq!(
            d12.CreateSharedHandle(&f, None, GENERIC_ALL, PCWSTR::null())
                .unwrap_err()
                .code(),
            E_NOTIMPL
        );
        let fence = section(&shared::Record::ours(shared::Kind::Fence, 1, 0).to_bytes());
        assert_eq!(open12(&d12, fence).unwrap_err().code(), E_NOTIMPL);
        let mut g: Option<ID3D11Fence> = None;
        assert!(
            a.cast::<ID3D11Device5>()
                .unwrap()
                .OpenSharedFence(fence, &mut g)
                .is_err()
        );
        let _ = windows::Win32::Foundation::CloseHandle(fence);
    }
}

/// Chromium's D3DSharedFence: a SHARED fence on device A, its NT handle opened on device B and
/// as a D3D12 fence; a signal on any of them is seen by all (D3D11 context, D3D12 queue and
/// CPU), and a D3D11 Wait returns only once the value is reached.
#[test]
fn shared_fences_signal_across_devices_and_apis() {
    let _devices = crate::com::test_devices::shared();
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Graphics::Direct3D12::*;
    switches(true, false);
    let (a, ca) = device();
    let (b, cb) = device();
    let d12 = device12();
    let ca4: ID3D11DeviceContext4 = ca.cast().unwrap();
    let cb4: ID3D11DeviceContext4 = cb.cast().unwrap();
    assert!(monitored_fences(&a), "Chromium's IsSupported check");
    // SAFETY: plain COM calls on live objects; handles closed after use.
    unsafe {
        let plain = fence11(&a, D3D11_FENCE_FLAG_NONE).unwrap();
        assert_eq!(
            plain
                .CreateSharedHandle(None, GENERIC_ALL, PCWSTR::null())
                .unwrap_err()
                .code(),
            E_INVALIDARG,
            "a fence not created shared has no handle"
        );
        assert!(
            fence11(&a, D3D11_FENCE_FLAG_SHARED_CROSS_ADAPTER).is_err(),
            "no cross-adapter fences"
        );
        let fa = fence11(&a, D3D11_FENCE_FLAG_SHARED).expect("shared fence");
        let h = fa
            .CreateSharedHandle(None, GENERIC_ALL, PCWSTR::null())
            .expect("NT handle");
        assert_eq!(record_of(h).kind, shared::Kind::Fence);
        let fb = open_fence11(&b, h).expect("OpenSharedFence on B");
        assert_eq!(
            fb.GetDevice().unwrap().cast::<IUnknown>().unwrap().as_raw(),
            b.cast::<IUnknown>().unwrap().as_raw(),
            "the opened fence is B's"
        );
        let fc = open12(&d12, h).expect("OpenSharedHandle as D3D12");
        let _ = CloseHandle(h);
        // A signals; B and D3D12 see it, and B's Wait returns with the value reached
        clear(&a, &ca, &tex(&a, 0), [1.0, 0.0, 0.0, 1.0]);
        ca4.Signal(&fa, 3).unwrap();
        cb4.Wait(&fb, 3).unwrap();
        assert!(
            fb.GetCompletedValue() >= 3,
            "B's Wait returned before A's signal completed"
        );
        assert!(reached(|e| fc.SetEventOnCompletion(3, e)));
        // a D3D12 queue signals; both D3D11 fences see it
        let q: ID3D12CommandQueue = d12
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .expect("queue");
        q.Signal(&fc, 5).unwrap();
        assert!(reached(|e| fa.SetEventOnCompletion(5, e)));
        assert!(reached(|e| fb.SetEventOnCompletion(5, e)));
        // a CPU signal through D3D12
        fc.Signal(8).unwrap();
        assert_eq!(fa.GetCompletedValue(), 8);
        // a D3D12 fence created shared opens on D3D11; a non-shared one has no handle
        let f12: ID3D12Fence = d12.CreateFence(2, D3D12_FENCE_FLAG_SHARED).unwrap();
        let h12 = d12
            .CreateSharedHandle(&f12, None, GENERIC_ALL, PCWSTR::null())
            .expect("D3D12 fence handle");
        let f11 = open_fence11(&a, h12).expect("D3D12 fence on D3D11");
        assert_eq!(f11.GetCompletedValue(), 2);
        let _ = CloseHandle(h12);
        let n12: ID3D12Fence = d12.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        assert_eq!(
            d12.CreateSharedHandle(&n12, None, GENERIC_ALL, PCWSTR::null())
                .unwrap_err()
                .code(),
            E_INVALIDARG
        );
        // resources and heaps keep their answer
        let mut heap: Option<ID3D12Heap> = None;
        d12.CreateHeap(
            &D3D12_HEAP_DESC {
                SizeInBytes: 65536,
                Properties: D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                Flags: D3D12_HEAP_FLAG_SHARED,
                ..Default::default()
            },
            &mut heap,
        )
        .expect("heap");
        let heap = heap.expect("heap");
        assert_eq!(
            d12.CreateSharedHandle(&heap, None, GENERIC_ALL, PCWSTR::null())
                .unwrap_err()
                .code(),
            E_NOTIMPL
        );
        // a fence opened from a handle is shared too
        let again = fb
            .CreateSharedHandle(None, GENERIC_ALL, PCWSTR::null())
            .expect("handle of an opened fence");
        assert_eq!(record_of(again).serial, record_of_fence_serial(&fa));
        let _ = CloseHandle(again);
    }
}

/// The serial a new NT handle to `f` names.
fn record_of_fence_serial(f: &ID3D11Fence) -> u32 {
    // SAFETY: a plain COM call; the handle is closed after the read.
    unsafe {
        let h = f
            .CreateSharedHandle(None, GENERIC_ALL, PCWSTR::null())
            .expect("NT handle");
        let s = record_of(h).serial;
        let _ = windows::Win32::Foundation::CloseHandle(h);
        s
    }
}

/// Named fence handles (D3D12 OpenSharedHandleByName), taken names (by a section or by another
/// object type: DXGI_ERROR_NAME_ALREADY_EXISTS), and stale or forged records.
#[test]
fn shared_fence_names_and_stale_records() {
    let _devices = crate::com::test_devices::shared();
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::CreateEventW;
    switches(true, false);
    let (a, _ca) = device();
    let (b, _cb) = device();
    let d12 = device12();
    // SAFETY: plain COM calls on live objects; handles closed after use.
    unsafe {
        let fa = fence11(&a, D3D11_FENCE_FLAG_SHARED).unwrap();
        let name = windows::core::w!("Local\\vmm-shared-fence-test");
        let hn = fa
            .CreateSharedHandle(None, GENERIC_ALL, name)
            .expect("named handle");
        let hb = d12
            .OpenSharedHandleByName(name, GENERIC_ALL)
            .expect("OpenSharedHandleByName");
        let fc = open12(&d12, hb).expect("opened by name");
        fc.Signal(4).unwrap();
        assert_eq!(fa.GetCompletedValue(), 4);
        assert_eq!(
            fa.CreateSharedHandle(None, GENERIC_ALL, name)
                .unwrap_err()
                .code(),
            DXGI_ERROR_NAME_ALREADY_EXISTS
        );
        let ev_name = windows::core::w!("Local\\vmm-shared-fence-event");
        let ev = CreateEventW(None, false, false, ev_name).unwrap();
        assert_eq!(
            fa.CreateSharedHandle(None, GENERIC_ALL, ev_name)
                .unwrap_err()
                .code(),
            DXGI_ERROR_NAME_ALREADY_EXISTS,
            "a name the app's event holds"
        );
        assert!(
            d12.OpenSharedHandleByName(windows::core::w!("Local\\vmm-no-such-fence"), GENERIC_ALL)
                .is_err()
        );
        let h = fa
            .CreateSharedHandle(None, GENERIC_ALL, PCWSTR::null())
            .unwrap();
        let r = record_of(h);
        let forged = [
            shared::Record {
                serial: r.serial.wrapping_add(1000),
                ..r
            },
            shared::Record {
                pid: r.pid ^ 0x40,
                ..r
            },
            shared::Record {
                nonce: r.nonce ^ 1,
                ..r
            },
            shared::Record {
                kind: shared::Kind::Texture,
                ..r
            },
        ]
        .map(|f| section(&f.to_bytes()));
        for (i, &x) in forged.iter().enumerate() {
            assert!(
                open_fence11(&b, x).is_err(),
                "forged record {i} opens nothing"
            );
            let _ = CloseHandle(x);
        }
        let ev2 = CreateEventW(None, false, false, PCWSTR::null()).unwrap();
        assert!(open_fence11(&b, ev2).is_err(), "not a section");
        let copy = section(&r.to_bytes());
        assert!(
            open_fence11(&b, copy).is_ok(),
            "a copy of the real record opens"
        );
        // without keep-alive the fence goes with its last object, handle or not
        drop(fc);
        drop(fa);
        assert!(open_fence11(&b, h).is_err(), "open after the last release");
        for x in [hn, hb, ev, ev2, h, copy] {
            let _ = CloseHandle(x);
        }
    }
}

/// With keep-alive an open NT handle (and the app's duplicates of it) keeps a released fence:
/// it opens with its value until the last handle is closed and the sweep ran.
#[test]
fn nt_handles_keep_fences_alive_until_closed() {
    let _devices = crate::com::test_devices::shared();
    use windows::Win32::Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows::Win32::System::Threading::GetCurrentProcess;
    switches(true, true);
    let (a, ca) = device();
    let (b, _cb) = device();
    // SAFETY: plain COM calls on live objects; handles closed after use.
    unsafe {
        let fa = fence11(&a, D3D11_FENCE_FLAG_SHARED).unwrap();
        ca.cast::<ID3D11DeviceContext4>()
            .unwrap()
            .Signal(&fa, 7)
            .unwrap();
        assert!(reached(|e| fa.SetEventOnCompletion(7, e)));
        let h = fa
            .CreateSharedHandle(None, GENERIC_ALL, PCWSTR::null())
            .unwrap();
        let copy = section(&record_of(h).to_bytes());
        let mut dup = HANDLE::default();
        let me = GetCurrentProcess();
        DuplicateHandle(me, h, me, &mut dup, 0, false, DUPLICATE_SAME_ACCESS).unwrap();
        drop(fa);
        shared::sweep(true);
        let fb = open_fence11(&b, h).expect("kept alive by its open handle");
        assert_eq!(fb.GetCompletedValue(), 7);
        drop(fb);
        let _ = CloseHandle(h);
        shared::sweep(true);
        assert!(
            open_fence11(&b, dup).is_ok(),
            "the app's duplicate still keeps it"
        );
        let _ = CloseHandle(dup);
        shared::sweep(true);
        assert!(
            open_fence11(&b, copy).is_err(),
            "gone once every handle is closed"
        );
        let _ = CloseHandle(copy);
    }
}

/// With keep-alive an open NT handle keeps a texture whose creator (and creator device) was
/// released: it opens on another device with the creator's contents. Needs the executor (Mac).
#[test]
fn nt_handles_keep_textures_alive_until_closed() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("nt_handles_keep_textures_alive_until_closed") {
        return;
    }
    use windows::Win32::Foundation::CloseHandle;
    switches(false, true);
    let (b, cb) = device();
    let nt = (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32;
    // SAFETY: plain COM calls on live objects; handles closed after use.
    unsafe {
        let (h, copy) = {
            let (a, ca) = device();
            let ta = tex(&a, nt);
            clear(&a, &ca, &ta, [0.0, 0.0, 1.0, 1.0]);
            ca.Flush();
            let h = ta
                .cast::<IDXGIResource1>()
                .unwrap()
                .CreateSharedHandle(None, 0x8000_0001, PCWSTR::null())
                .expect("NT handle");
            (h, section(&record_of(h).to_bytes()))
        };
        shared::sweep(true);
        let tb = open1(&b, h).expect("kept alive by its open handle");
        assert_eq!(
            corners(&b, &cb, &tb),
            [0xff00_00ff; 2],
            "the creator's blue clear (B8G8R8A8 bytes ff 00 00 ff)"
        );
        drop(tb);
        let _ = CloseHandle(h);
        shared::sweep(true);
        assert!(open1(&b, copy).is_err(), "gone once its handle is closed");
        let _ = CloseHandle(copy);
    }
}

/// A non-keyed shared texture makes its device's Flush wait only while it lives (backlog 98).
/// Needs the executor (Mac).
#[test]
fn flush_waits_only_while_a_plain_shared_texture_lives() {
    let _devices = crate::com::test_devices::shared();
    let (a, _ca) = device();
    let waits = || {
        let d = a.cast_object_ref::<Device>().expect("our device");
        rec(&d.gpu, |r| r.flush_waits()).unwrap_or(false)
    };
    assert!(!waits());
    let t = tex(&a, D3D11_RESOURCE_MISC_SHARED.0 as u32);
    let t2 = tex(&a, D3D11_RESOURCE_MISC_SHARED.0 as u32);
    assert!(waits(), "a live non-keyed shared texture");
    drop(t);
    assert!(waits(), "one is still alive");
    drop(t2);
    assert!(!waits(), "Flush is a hint again");
    let _k = tex(&a, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32);
    assert!(!waits(), "a keyed-mutex texture hands over by its mutex");
}

/// NtQueryObject failing: the sweep lets the entry go (as without keep-alive) instead
/// of keeping the object until the process exits.
#[test]
fn a_failed_handle_count_lets_the_kept_fence_go() {
    let _devices = crate::com::test_devices::shared();
    use windows::Win32::Foundation::CloseHandle;
    switches(true, true);
    let (a, _ca) = device();
    let (b, _cb) = device();
    // SAFETY: plain COM calls on live objects; the handle is closed after use.
    unsafe {
        let fa = fence11(&a, D3D11_FENCE_FLAG_SHARED).unwrap();
        let h = fa
            .CreateSharedHandle(None, GENERIC_ALL, PCWSTR::null())
            .unwrap();
        drop(fa);
        shared::sweep(true);
        assert!(open_fence11(&b, h).is_ok(), "kept while the count reads");
        shared::test_switch::QUERY_FAILS.with(|c| c.set(true));
        shared::sweep(true);
        shared::test_switch::QUERY_FAILS.with(|c| c.set(false));
        assert!(
            open_fence11(&b, h).is_err(),
            "let go although the app's handle is open"
        );
        let _ = CloseHandle(h);
    }
}

/// With keep-alive our duplicate holds a named section's name: a new handle under that name right
/// after the app closed the old one must not fail with NAME_ALREADY_EXISTS.
#[test]
fn a_closed_name_is_free_at_once_with_keep_alive() {
    let _devices = crate::com::test_devices::shared();
    use windows::Win32::Foundation::CloseHandle;
    switches(true, true);
    let (a, _ca) = device();
    // SAFETY: plain COM calls on live objects; handles closed after use.
    unsafe {
        let fa = fence11(&a, D3D11_FENCE_FLAG_SHARED).unwrap();
        let name = windows::core::w!("Local\\vmm-shared-fence-reuse");
        let h1 = fa.CreateSharedHandle(None, GENERIC_ALL, name).unwrap();
        // a sweep just ran: a throttled one would skip the next 50 ms
        shared::sweep(true);
        let _ = CloseHandle(h1);
        let h2 = fa
            .CreateSharedHandle(None, GENERIC_ALL, name)
            .expect("the name is free again");
        assert!(
            fa.CreateSharedHandle(None, GENERIC_ALL, name).is_err(),
            "still taken while h2 is open"
        );
        let _ = CloseHandle(h2);
    }
}

/// A D3D11 Wait for a value issued but never completed (a CPU Signal lowered the fence after it)
/// returns after SHARED_WAIT_MS, not null_wait_ms.
#[test]
fn a_wait_on_a_stale_issued_value_is_bounded() {
    let _devices = crate::com::test_devices::shared();
    switches(true, false);
    let (a, ca) = device();
    let c4: ID3D11DeviceContext4 = ca.cast().unwrap();
    // SAFETY: plain COM calls on live objects.
    unsafe {
        let fa = fence11(&a, D3D11_FENCE_FLAG_SHARED).unwrap();
        let h = fa
            .CreateSharedHandle(None, GENERIC_ALL, PCWSTR::null())
            .unwrap();
        let _ = windows::Win32::Foundation::CloseHandle(h);
        let inner = &fa
            .cast_object_ref::<super::dev11x::Fence>()
            .expect("our fence")
            .inner;
        inner.issued.fetch_max(5, Ordering::AcqRel);
        let t = std::time::Instant::now();
        c4.Wait(&fa, 5).unwrap();
        let ms = t.elapsed().as_millis() as u64;
        assert!(
            (super::dev11x::SHARED_WAIT_MS - 100..5_000).contains(&ms),
            "waited {ms} ms"
        );
        assert_eq!(fa.GetCompletedValue(), 0);
    }
}
