//! `VMMATE_D3D_DYNPOOL=1` through the COM layer under Wine (scripts/d3d-wine-tests.py):
//! dynamic buffers discarded many times per submission never wait, NO_OVERWRITE keeps the
//! region and its contents, and buffers mapped and released on several threads share the
//! device's pool.

use super::release_tests::device;
use super::*;

const LEN: u32 = 64 << 10;

fn dynamic_vb(dev: &ID3D11Device, fill: u8) -> ID3D11Buffer {
    let d = D3D11_BUFFER_DESC {
        ByteWidth: LEN,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let init = vec![fill; LEN as usize];
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: init.as_ptr().cast(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let mut b = None;
    // SAFETY: plain COM call; `init` outlives it.
    unsafe { dev.CreateBuffer(&d, Some(&data), Some(&mut b)) }.unwrap();
    b.unwrap()
}

fn map(ctx: &ID3D11DeviceContext, b: &ID3D11Buffer, ty: D3D11_MAP) -> *mut u8 {
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: plain COM call.
    unsafe { ctx.Map(b, 0, ty, 0, Some(&mut m)) }.unwrap();
    m.pData.cast()
}

fn unmap(ctx: &ID3D11DeviceContext, b: &ID3D11Buffer) {
    // SAFETY: plain COM call.
    unsafe { ctx.Unmap(b, 0) };
}

fn in_place(dev: &ID3D11Device) -> bool {
    let d = dev.cast_object_ref::<Device>().unwrap();
    rec(&d.gpu, |r| r.supports_buffer_memory()).unwrap()
}

fn submitted(dev: &ID3D11Device) -> u64 {
    let d = dev.cast_object_ref::<Device>().unwrap();
    rec(&d.gpu, |r| r.submitted_fence()).unwrap()
}

/// 64 discards with no submission between: (pool) no fence submitted, every pointer new
/// until regions come back; (per-buffer path, the control) the 9th waits, which submits.
fn discards_without_submission(pool: bool) -> Option<(u64, usize)> {
    crate::dynpool::force(Some(pool));
    let (dev, ctx) = device();
    crate::dynpool::force(None);
    if !in_place(&dev) {
        eprintln!("SKIP: no in-place dynamic buffers on this consumer");
        return None;
    }
    let b = dynamic_vb(&dev, 0x5a);
    let p = map(&ctx, &b, D3D11_MAP_WRITE_NO_OVERWRITE);
    // SAFETY: the mapped buffer, `LEN` bytes.
    let s = unsafe { std::slice::from_raw_parts(p, LEN as usize) };
    assert!(
        s.iter().all(|&x| x == 0x5a),
        "the first map holds the initial data"
    );
    unmap(&ctx, &b);
    let before = submitted(&dev);
    let mut seen = std::collections::HashSet::new();
    for i in 0..64u8 {
        let p = map(&ctx, &b, D3D11_MAP_WRITE_DISCARD);
        seen.insert(p as usize);
        // SAFETY: as above.
        unsafe { std::ptr::write_bytes(p, i, LEN as usize) };
        unmap(&ctx, &b);
    }
    let after = submitted(&dev);
    // NO_OVERWRITE after the discards: same region, last contents
    let p = map(&ctx, &b, D3D11_MAP_WRITE_DISCARD);
    // SAFETY: as above.
    unsafe { std::ptr::write_bytes(p, 0xc3, LEN as usize) };
    unmap(&ctx, &b);
    let q = map(&ctx, &b, D3D11_MAP_WRITE_NO_OVERWRITE);
    assert_eq!(p, q);
    // SAFETY: as above.
    let s = unsafe { std::slice::from_raw_parts(q, LEN as usize) };
    assert!(s.iter().all(|&x| x == 0xc3));
    unmap(&ctx, &b);
    Some((after - before, seen.len()))
}

#[test]
fn pooled_discards_never_wait_for_unsubmitted_work() {
    let Some((submits, regions)) = discards_without_submission(true) else {
        return;
    };
    assert_eq!(submits, 0, "a discard waited (flushed) for the GPU");
    assert_eq!(
        regions, 64,
        "every discard got a region no queued work reads"
    );
}

#[test]
fn per_buffer_discards_wait_after_eight_the_control() {
    let Some((submits, regions)) = discards_without_submission(false) else {
        return;
    };
    assert!(submits > 0, "main's per-buffer path flushes to wait");
    assert!(regions > 1 && regions <= 8, "{regions}");
}

#[test]
fn buffers_on_several_threads_share_the_pool() {
    crate::dynpool::force(Some(true));
    let (dev, ctx) = device();
    crate::dynpool::force(None);
    let mt: ID3D11Multithread = ctx.cast().unwrap();
    // SAFETY: plain COM call.
    unsafe {
        let _ = mt.SetMultithreadProtected(true);
    }
    let (d, c) = (dev.as_raw() as usize, ctx.as_raw() as usize);
    let ts: Vec<_> = (0..4u8)
        .map(|t| {
            std::thread::spawn(move || {
                let (d, c) = (d as *mut c_void, c as *mut c_void);
                // SAFETY: the main thread's references keep both alive.
                let dev = unsafe { ID3D11Device::from_raw_borrowed(&d) }.unwrap();
                // SAFETY: as above.
                let ctx = unsafe { ID3D11DeviceContext::from_raw_borrowed(&c) }.unwrap();
                for round in 0..8u8 {
                    let b = dynamic_vb(dev, t);
                    for i in 0..24u8 {
                        let v = t.wrapping_mul(31).wrapping_add(i ^ round);
                        let p = map(ctx, &b, D3D11_MAP_WRITE_DISCARD);
                        // SAFETY: the mapped buffer, `LEN` bytes.
                        unsafe { std::ptr::write_bytes(p, v, LEN as usize) };
                        unmap(ctx, &b);
                        let q = map(ctx, &b, D3D11_MAP_WRITE_NO_OVERWRITE);
                        // SAFETY: as above.
                        let s = unsafe { std::slice::from_raw_parts(q, LEN as usize) };
                        assert!(
                            s.iter().all(|&x| x == v),
                            "thread {t} round {round} map {i}"
                        );
                        unmap(ctx, &b);
                    }
                    if round % 3 == 0 {
                        // SAFETY: plain COM call.
                        unsafe { ctx.Flush() };
                    }
                }
            })
        })
        .collect();
    for t in ts {
        t.join().unwrap();
    }
}
