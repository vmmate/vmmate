//! Recorder-level tests of d3d9-tables-o.md OM-5 with OM-2, OM-2a, OM-4 and OM-4a
//! (docs/designs/d3d9-section-o-clean.md): which system-memory copies are handed over to the
//! executor (those of default-pool images the application cannot lock: the destinations of
//! UpdateTexture and UpdateSurface), that a copy out of a handed-over level returns the bytes
//! copied in, that every image the application can lock keeps its copies, which locks of
//! level 0 carry a chain to the executor, and which lock pointers stay.
//! The fake consumer keeps the levels it is sent and returns them to read-backs, as an
//! executor does; a level it was never sent whole reads back as 0xEE bytes, so a read-back
//! that must not happen shows in the bytes as well as in the count.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use vmmate_d3d9::format::d3dfmt;
use vmmate_d3d9::resource::{pool, usage};
use vmmate_gpucmd::{Any, Cmd, Consumer, Ext};

use super::*;

#[derive(Default)]
struct Executor {
    /// By (resource, subresource): the bytes of one data row and the level's rows, tightly
    /// packed, as the last whole-level upload and the rectangles after it left them.
    levels: HashMap<(u32, u32), (usize, Vec<u8>)>,
    readbacks: usize,
}

type Exec = Arc<Mutex<Executor>>;

fn recorder() -> (Recorder, Exec) {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    let (heap, heap_len) = r.heap_memory();
    let heap = heap as usize;
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let exec: Exec = Arc::default();
    let shared = exec.clone();
    r.set_kick(Box::new(move || {
        while let Some(cmd) = c.next_any() {
            let mut e = shared.lock().unwrap();
            let fence = match cmd.expect("valid command") {
                Any::Core(Cmd::Fence { value }) => Some(value),
                Any::Core(Cmd::UpdateSubresource {
                    id,
                    subresource,
                    dst_box,
                    row_pitch,
                    data,
                    ..
                }) => {
                    // SAFETY: the heap outlives the kick hook as the ring does, and the
                    // producer leaves a range it sent alone until the consumer has seen it.
                    let mem = unsafe { std::slice::from_raw_parts(heap as *const u8, heap_len) };
                    let bytes = data.resolve(mem).expect("upload bytes");
                    let row = (row_pitch as usize).max(1);
                    match dst_box {
                        None => {
                            e.levels.insert((id, subresource), (row, bytes.to_vec()));
                        }
                        // a rectangle of a 4-byte format (the only partial uploads made here)
                        Some(b) => {
                            if let Some((level_row, level)) = e.levels.get_mut(&(id, subresource)) {
                                for (i, src) in bytes.chunks(row).enumerate() {
                                    let at =
                                        (b.top as usize + i) * *level_row + b.left as usize * 4;
                                    if let Some(dst) = level.get_mut(at..at + src.len()) {
                                        dst.copy_from_slice(src);
                                    }
                                }
                            }
                        }
                    }
                    None
                }
                Any::Ext(Ext::Readback {
                    resource,
                    subresource,
                    src_box,
                    offset,
                    len,
                    ..
                }) => {
                    let n = len as usize;
                    let mut out = vec![0xEEu8; n];
                    if src_box.is_none()
                        && let Some((_, level)) = e.levels.get(&(resource, subresource))
                    {
                        let k = n.min(level.len());
                        out[..k].copy_from_slice(&level[..k]);
                    }
                    e.readbacks += 1;
                    let at = offset as usize;
                    assert!(at.checked_add(n).is_some_and(|end| end <= heap_len));
                    // SAFETY: in the heap (checked); the producer waits for the fence that
                    // follows before it reads the range.
                    unsafe {
                        std::ptr::copy_nonoverlapping(out.as_ptr(), (heap as *mut u8).add(at), n)
                    };
                    None
                }
                _ => None,
            };
            drop(e);
            if let Some(v) = fence {
                c.signal_fence(v);
            }
        }
    }));
    (r, exec)
}

/// The two switches for this test thread, back to the environment's when dropped.
struct Switches;

impl Switches {
    fn set(nowait: bool, keep: bool) -> Switches {
        crate::d3d9::LOCK_NOWAIT_TEST.with(|c| c.set(Some(nowait)));
        crate::d3d9::KEEP_COPIES_TEST.with(|c| c.set(Some(keep)));
        Switches
    }
}

impl Drop for Switches {
    fn drop(&mut self) {
        crate::d3d9::LOCK_NOWAIT_TEST.with(|c| c.set(None));
        crate::d3d9::KEEP_COPIES_TEST.with(|c| c.set(None));
    }
}

/// VMMATE_D3D9_LOCK_NOWAIT off and on: every test runs with both.
const NOWAIT: [bool; 2] = [false, true];

/// \`lockable\`: ImageDesc's flag, which only a render target takes (CreateRenderTarget's
/// Lockable); every other image is lockable or not by \`resource::lockable\`, so a default-pool
/// texture is lockable only with D3DUSAGE_DYNAMIC, as Direct3D 9 creates it.
#[allow(
    clippy::too_many_arguments,
    reason = "ImageDesc's fields a test varies, one argument each"
)]
fn image(
    r: &mut Recorder,
    kind: ImageKind,
    f: u32,
    size: (u32, u32),
    levels: u32,
    pool_: u32,
    usage_: u32,
    lockable: bool,
) -> Arc<Image> {
    let g = Arc::new(Graveyard::default());
    Arc::new(
        create_image(
            Some(r),
            &g,
            ImageDesc {
                kind,
                d3dfmt: f,
                width: size.0,
                height: size.1,
                depth: 1,
                levels,
                usage: usage_,
                pool: pool_,
                samples: 1,
                lockable,
            },
        )
        .expect("image"),
    )
}

fn tex(
    r: &mut Recorder,
    f: u32,
    w: u32,
    h: u32,
    levels: u32,
    pool_: u32,
    usage_: u32,
) -> Arc<Image> {
    image(
        r,
        ImageKind::Texture,
        f,
        (w, h),
        levels,
        pool_,
        usage_,
        false,
    )
}

/// A cube texture: six faces of \`levels\` levels (subresource = face x levels + level).
fn cube(r: &mut Recorder, f: u32, edge: u32, levels: u32, pool_: u32) -> Arc<Image> {
    image(r, ImageKind::Cube, f, (edge, edge), levels, pool_, 0, false)
}

/// What the executor holds of \`sub\` (what a draw would sample).
fn sent(e: &Exec, t: &Image, sub: u32) -> Option<Vec<u8>> {
    e.lock()
        .unwrap()
        .levels
        .get(&(t.id, sub))
        .map(|l| l.1.clone())
}

fn readbacks(e: &Exec) -> usize {
    e.lock().unwrap().readbacks
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed))
        .collect()
}

/// Locks the whole of \`sub\` with \`flags\`, writes \`bytes\` from its first byte and unlocks; the
/// lock's pointer.
fn write(t: &Image, r: &mut Recorder, sub: u32, flags: u32, bytes: &[u8]) -> usize {
    let (p, _, _) = t.app_lock(Some(&mut *r), sub, None, flags).expect("lock");
    assert!(bytes.len() <= t.sub_bytes(sub));
    // SAFETY: the whole level is mapped, and \`bytes\` is no longer than it.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()) };
    t.unlock(r, sub, None).expect("unlock");
    r.flush();
    p as usize
}

/// A read-only lock of the whole of \`sub\`: its pointer, the level's bytes and the read-backs
/// the lock made.
fn read(t: &Image, r: &mut Recorder, e: &Exec, sub: u32) -> (usize, Vec<u8>, usize) {
    let before = readbacks(e);
    let (p, _, _) = t
        .app_lock(Some(&mut *r), sub, None, lock::READONLY)
        .expect("lock");
    // SAFETY: the whole level is mapped.
    let bytes = unsafe { std::slice::from_raw_parts(p, t.sub_bytes(sub)) }.to_vec();
    t.unlock(r, sub, None).expect("unlock");
    r.flush();
    (p as usize, bytes, readbacks(e) - before)
}

/// Locks level 0 (\`rect\` as LockRect takes it), writes \`bytes\` at \`offset\` from the lock's
/// pointer and unlocks: a write into another level of the chain (OM-4).
fn write_through_level_0(
    t: &Image,
    r: &mut Recorder,
    rect: Option<[i32; 6]>,
    offset: usize,
    bytes: &[u8],
) {
    let (p, _, _) = t.app_lock(Some(&mut *r), 0, rect, 0).expect("lock");
    // SAFETY: the other levels follow level 0 in one block (OM-2), the callers write inside
    // a level of the chain, and their rectangles start at level 0's first byte.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(offset), bytes.len()) };
    t.unlock(r, 0, None).expect("unlock");
    r.flush();
}

/// UpdateSurface of a whole level (com.rs update_surface: copy_from_cpu with \`release\`):
/// \`bytes\` (the level's, or the first of them) written into a system-memory image of
/// \`t\`'s shape and copied into \`sub\` of \`t\`.
fn update(t: &Image, r: &mut Recorder, sub: u32, bytes: &[u8]) {
    let size = (t.width, t.height);
    let src = image(
        r,
        t.kind,
        t.d3dfmt,
        size,
        t.levels,
        pool::SYSTEMMEM,
        0,
        false,
    );
    write(&src, r, sub, 0, bytes);
    t.copy_from_cpu(r, &src, sub, sub, None, true)
        .expect("copy");
    r.flush();
}

/// A copy out of \`sub\` (the source of UpdateSurface, StretchRect, a rectangle copy:
/// [\`Image::source_bytes\`]): the level's bytes (zeros for a level never written) and the
/// read-backs the copy made.
fn fetch(t: &Image, r: &mut Recorder, e: &Exec, sub: u32) -> (Vec<u8>, usize) {
    let before = readbacks(e);
    let bytes = t
        .source_bytes(r, sub)
        .expect("copy out")
        .unwrap_or_else(|| vec![0; t.sub_bytes(sub)]);
    (bytes, readbacks(e) - before)
}

/// The system-memory copy of \`sub\` is current (not handed over).
fn kept(t: &Image, sub: u32) -> bool {
    t.cpu.lock().unwrap().get(sub as usize).is_some()
}

fn allocated(t: &Image) -> bool {
    t.cpu.lock().unwrap().is_allocated()
}

/// An 8 x 8 A8R8G8B8 texture with four levels, each filled with its own pattern: a texture the
/// application can lock (managed, system memory) through each level's own lock; a default-pool
/// one as UpdateTexture fills it (com.rs update_texture: every level copied from a
/// system-memory texture, then \`release_subs\`). The texture and the patterns.
fn filled(r: &mut Recorder, pool_: u32) -> (Arc<Image>, Vec<Vec<u8>>) {
    let t = tex(r, d3dfmt::A8R8G8B8, 8, 8, 4, pool_, 0);
    let fill: Vec<Vec<u8>> = (0..4u32)
        .map(|l| pattern(t.sub_bytes(l), l as u8 + 1))
        .collect();
    if t.lock_ok {
        for l in 0..4u32 {
            write(&t, r, l, 0, &fill[l as usize]);
        }
        return (t, fill);
    }
    let src = tex(r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::SYSTEMMEM, 0);
    for l in 0..4u32 {
        write(&src, r, l, 0, &fill[l as usize]);
        t.copy_from_cpu(r, &src, l, l, None, false).expect("copy");
    }
    t.release_subs(0..4);
    r.flush();
    (t, fill)
}

/// OM-T5 (OM-5) for the formats the executor stores as the application wrote them, on what is
/// handed over: the destination of UpdateSurface in a default-pool texture, which the
/// application cannot lock. The copy goes once the executor holds the level and the memory is
/// given back; a copy out of the level ([\`Image::source_bytes\`], and copy_from_cpu with it as
/// the source) fetches it back bit for bit, and the copy is kept from then on until the next
/// copy into the level hands it over again.
#[test]
fn om_t5_a_handed_over_level_comes_back_bit_for_bit() {
    let formats = [
        d3dfmt::A8R8G8B8,
        d3dfmt::A8B8G8R8,
        d3dfmt::Q8W8V8U8,
        d3dfmt::G16R16,
        d3dfmt::A16B16G16R16,
        d3dfmt::A32B32G32R32F,
        d3dfmt::DXT1,
        d3dfmt::DXT3,
        d3dfmt::DXT5,
    ];
    let mut handed = 0;
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        for f in formats {
            let (mut r, e) = recorder();
            let t = tex(&mut r, f, 16, 16, 1, pool::DEFAULT, 0);
            assert!(!t.lock_ok, "{f:#x}: not lockable without D3DUSAGE_DYNAMIC");
            if t.fmt.conv != format::Conv::None {
                // stored in another layout on this device: kept (the next test's case)
                continue;
            }
            handed += 1;
            let want = pattern(t.sub_bytes(0), 3);
            update(&t, &mut r, 0, &want);
            assert_eq!(sent(&e, &t, 0), Some(want.clone()), "{f:#x}");
            assert!(!kept(&t, 0), "{f:#x}: handed over after the copy");
            assert!(!allocated(&t), "{f:#x}: the memory is given back");
            assert_eq!(
                fetch(&t, &mut r, &e, 0),
                (want.clone(), 1),
                "{f:#x} nowait {nowait}"
            );
            assert!(kept(&t, 0), "{f:#x}: kept after the fetch");
            let again = (want.clone(), 0);
            assert_eq!(fetch(&t, &mut r, &e, 0), again, "{f:#x}");
            // as the source of a copy, as UpdateSurface takes one
            let out = tex(&mut r, f, 16, 16, 1, pool::DEFAULT, 0);
            out.copy_from_cpu(&mut r, &t, 0, 0, None, true)
                .expect("copy");
            r.flush();
            assert_eq!(sent(&e, &out, 0), Some(want.clone()), "{f:#x}");
            // a later copy into the level goes up and is handed over again
            let next = pattern(t.sub_bytes(0), 9);
            update(&t, &mut r, 0, &next);
            assert_eq!(sent(&e, &t, 0), Some(next.clone()), "{f:#x}");
            assert!(!kept(&t, 0) && !allocated(&t), "{f:#x}");
            assert_eq!(fetch(&t, &mut r, &e, 0), (next, 1), "{f:#x}");
        }
    }
    // A8R8G8B8 and its like at least, with the switch off and on
    assert!(handed >= 2 * 6, "{handed}");
}

/// OM-T5 (OM-5: "where it cannot ... it keeps the copy") and the policy's other keeps. On the
/// destination of UpdateSurface in a default-pool texture: a format stored in another layout
/// (palettized, luminance, 16-bit, 24-bit), a format with a byte no channel owns, a level whose
/// rows end in padding, and every format under VMMATE_D3D9_KEEP_COPIES; no copy out reads back
/// and each returns the bytes copied in, padding included. On images the application can lock
/// (Image::hands_over): a D3DUSAGE_DYNAMIC texture and a managed one (OM-2a (3) as we
/// decided it); no lock reads back and each returns the bytes written at the same address.
#[test]
fn om_t5_copies_the_executor_cannot_return_are_kept() {
    let cases = [
        (d3dfmt::P8, 16, pool::DEFAULT, 0, false),
        (d3dfmt::L8, 16, pool::DEFAULT, 0, false),
        (d3dfmt::R5G6B5, 16, pool::DEFAULT, 0, false),
        (d3dfmt::R5G6B5, 5, pool::DEFAULT, 0, false),
        (d3dfmt::R8G8B8, 13, pool::DEFAULT, 0, false),
        (d3dfmt::X8R8G8B8, 16, pool::DEFAULT, 0, false),
        (d3dfmt::R16F, 5, pool::DEFAULT, 0, false),
        (d3dfmt::A8R8G8B8, 16, pool::DEFAULT, usage::DYNAMIC, false),
        (d3dfmt::A8R8G8B8, 16, pool::MANAGED, 0, false),
        (d3dfmt::DXT1, 16, pool::MANAGED, 0, false),
        (d3dfmt::A8R8G8B8, 16, pool::DEFAULT, 0, true),
        (d3dfmt::DXT5, 16, pool::DEFAULT, 0, true),
    ];
    for nowait in NOWAIT {
        for (f, w, pool_, usage_, keep) in cases {
            let _s = Switches::set(nowait, keep);
            let (mut r, e) = recorder();
            let t = tex(&mut r, f, w, 4, 1, pool_, usage_);
            let at = format!("{f:#x} {w} wide pool {pool_} usage {usage_:#x} keep {keep}");
            let want = pattern(t.sub_bytes(0), 5);
            if !t.lock_ok {
                update(&t, &mut r, 0, &want);
                assert!(kept(&t, 0) && allocated(&t), "{at}");
                for _ in 0..3 {
                    assert_eq!(fetch(&t, &mut r, &e, 0), (want.clone(), 0), "{at}");
                }
                continue;
            }
            let p = write(&t, &mut r, 0, 0, &want);
            assert!(kept(&t, 0) && allocated(&t), "{at}");
            for _ in 0..3 {
                assert_eq!(read(&t, &mut r, &e, 0), (p, want.clone(), 0), "{at}");
            }
        }
    }
}

/// VMMATE_D3D9_KEEP_COPIES=1, the kill switch: a mipmapped default-pool texture filled as
/// UpdateTexture fills it keeps every copy and its memory, so no copy out reads back; and a
/// managed texture filled through level 0 and level by level keeps every copy and pointer, the
/// first lock's, with OM-2's offsets between them.
#[test]
fn keep_copies_keeps_every_copy_and_pointer() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, true);
        let (mut r, e) = recorder();
        let (t, fill) = filled(&mut r, pool::DEFAULT);
        assert!((0..4).all(|l| kept(&t, l)) && allocated(&t));
        for l in 0..4u32 {
            assert_eq!(
                fetch(&t, &mut r, &e, l),
                (fill[l as usize].clone(), 0),
                "level {l}"
            );
        }

        let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::MANAGED, 0);
        write_through_level_0(&t, &mut r, None, 256, &[0x7F; 64]);
        assert_eq!(sent(&e, &t, 1), Some(vec![0x7F; 64]));
        let mut want = vec![vec![0u8; 256], vec![0x7Fu8; 64]];
        let first: Vec<usize> = (0..2).map(|l| read(&t, &mut r, &e, l).0).collect();
        assert_eq!(first[1] - first[0], 256);
        for l in 2..4u32 {
            want.push(pattern(t.sub_bytes(l), l as u8));
            write(&t, &mut r, l, 0, &want[l as usize]);
        }
        write_through_level_0(&t, &mut r, None, 0, &[]);
        for _ in 0..2 {
            for l in 0..4u32 {
                let (p, got, n) = read(&t, &mut r, &e, l);
                assert!(kept(&t, l) && n == 0, "level {l}");
                assert_eq!(got, want[l as usize], "level {l}");
                if l < 2 {
                    assert_eq!(p, first[l as usize], "level {l}");
                }
            }
        }
        assert_eq!(readbacks(&e), 0);
    }
}

/// OM-5 ("A level that was never written reads as zeros") in a default-pool cube texture of one
/// level, after UpdateSurface handed another face over: a face the executor was never sent is
/// not read back and copies out as zeros. And a fresh default-pool texture, with nothing handed
/// over: its levels copy out as zeros, also into another texture.
#[test]
fn om_5_a_face_never_written_reads_as_zeros() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let t = cube(&mut r, d3dfmt::A8R8G8B8, 8, 1, pool::DEFAULT);
        let want = pattern(256, 5);
        update(&t, &mut r, 1, &want);
        assert!(!kept(&t, 1));
        let (got, n) = fetch(&t, &mut r, &e, 0);
        assert_eq!(n, 0, "the executor was never sent face 0");
        assert_eq!(got, vec![0u8; 256]);
        assert_eq!(fetch(&t, &mut r, &e, 1), (want, 1), "nowait {nowait}");

        let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 2, pool::DEFAULT, 0);
        for sub in 0..2 {
            let (got, n) = fetch(&t, &mut r, &e, sub);
            assert!(n == 0 && got.iter().all(|&b| b == 0), "level {sub}");
        }
        let out = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 2, pool::DEFAULT, 0);
        out.copy_from_cpu(&mut r, &t, 1, 1, None, true)
            .expect("copy");
        r.flush();
        assert_eq!(sent(&e, &out, 1), Some(vec![0u8; 64]));
    }
}

/// OM-T4 (OM-4) without its draw, at the first lock of level 0 of a fresh texture, in the managed
/// pool and in system memory: bytes written at level 1's offset are level 1's contents for the
/// executor (managed) and at a later lock; the levels not written read as zeros. No copy is
/// handed over and no lock reads back.
#[test]
fn om_t4_a_chain_written_through_level_0() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        for pool_ in [pool::MANAGED, pool::SYSTEMMEM] {
            let (mut r, e) = recorder();
            let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool_, 0);
            write_through_level_0(&t, &mut r, None, 256, &[0x7F; 64]);
            if pool_ == pool::MANAGED {
                // sent, and every copy kept (system memory has no executor texture)
                assert_eq!(sent(&e, &t, 1), Some(vec![0x7F; 64]));
                assert!((0..4).all(|l| kept(&t, l)));
            }
            let (_, got, n) = read(&t, &mut r, &e, 1);
            assert_eq!((got, n), (vec![0x7Fu8; 64], 0), "pool {pool_}");
            for (sub, len) in [(2, 16), (3, 4)] {
                let (_, got, n) = read(&t, &mut r, &e, sub);
                assert_eq!((got, n), (vec![0u8; len], 0), "pool {pool_} level {sub}");
            }
            assert_eq!(read(&t, &mut r, &e, 0).1, vec![0u8; 256], "pool {pool_}");
            assert_eq!(readbacks(&e), 0, "pool {pool_}");
        }
    }
}

/// OM-T4a's sequence (OM-4a, Windows run 10) without its draws, on a managed texture whose levels
/// were each filled through their own lock. A second whole-level lock of level 0 that writes at
/// level 1's offset: level 1's lock reads the bytes and the executor has them, so not only the
/// first lock of level 0 carries the chain. Then a lock of level 0 with the rectangle
/// (0, 0, 1, 1) that writes there: level 1's lock reads the new bytes and the executor still has
/// the earlier ones, until an unlock sends the whole level. A system-memory texture: both locks
/// read the same. Filling level by level, and every lock after it, reads nothing back.
#[test]
fn om_t4a_later_and_rectangle_locks_of_level_0() {
    let green: Vec<u8> = [0x00, 0xFF, 0x00, 0xFF].repeat(16);
    let white = vec![0xFFu8; 64];
    let corner = Some([0, 0, 0, 1, 1, 1]);
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let (t, fill) = filled(&mut r, pool::MANAGED);
        assert!((0..4).all(|l| kept(&t, l)) && allocated(&t));
        for l in 0..4u32 {
            assert_eq!(sent(&e, &t, l), Some(fill[l as usize].clone()), "level {l}");
        }

        // a second whole-level lock of level 0 carries the chain again
        write_through_level_0(&t, &mut r, None, 256, &green);
        assert_eq!(
            sent(&e, &t, 1),
            Some(green.clone()),
            "a later lock carries it"
        );
        assert_eq!(sent(&e, &t, 0), Some(fill[0].clone()));
        assert_eq!(sent(&e, &t, 2), Some(fill[2].clone()));
        assert_eq!(read(&t, &mut r, &e, 1).1, green, "nowait {nowait}");

        // a lock with a rectangle: the bytes stay in the copy
        write_through_level_0(&t, &mut r, corner, 256, &white);
        assert_eq!(
            sent(&e, &t, 1),
            Some(green.clone()),
            "a rectangle lock does not"
        );
        for _ in 0..2 {
            let (_, got, n) = read(&t, &mut r, &e, 1);
            assert_eq!((got, n), (white.clone(), 0), "nowait {nowait}");
        }
        for l in [2u32, 3] {
            let (_, got, n) = read(&t, &mut r, &e, l);
            assert_eq!((got, n), (fill[l as usize].clone(), 0), "level {l}");
        }
        // ... until an unlock sends the whole level: its own, or level 0's whole-level one
        write(&t, &mut r, 1, 0, &[]);
        assert_eq!(sent(&e, &t, 1), Some(white.clone()));
        write_through_level_0(&t, &mut r, corner, 256, &green);
        assert_eq!(sent(&e, &t, 1), Some(white.clone()));
        write_through_level_0(&t, &mut r, None, 0, &[]);
        assert_eq!(sent(&e, &t, 1), Some(green.clone()));
        assert_eq!(read(&t, &mut r, &e, 1).1, green, "nowait {nowait}");
        assert_eq!(read(&t, &mut r, &e, 0).1, fill[0], "nowait {nowait}");
        assert!((0..4).all(|l| kept(&t, l)));
        assert_eq!(readbacks(&e), 0, "nothing is read back");

        // a system-memory texture: both locks read the same
        let (t, fill) = filled(&mut r, pool::SYSTEMMEM);
        for (rect, bytes) in [(None, &green), (corner, &white)] {
            write_through_level_0(&t, &mut r, rect, 256, bytes);
            let (_, got, n) = read(&t, &mut r, &e, 1);
            assert_eq!((&got, n), (bytes, 0));
            assert_eq!(read(&t, &mut r, &e, 2).1, fill[2]);
        }
    }
}

/// OM-T4a (OM-4a, Windows run 10) without its draws, in the managed pool: every level filled
/// through its own lock, then a second whole-level lock of level 0 that writes 16 green
/// texels at level 1's offset: level 1's lock reads green and the executor has green. Then a
/// lock of level 0 with the rectangle (0, 0, 1, 1) that writes 16 white texels there: level
/// 1's lock reads white and the executor still has green. No copy is handed over, nothing
/// is read back, and every lock returns its level's first pointer (OM-2a (3) as decided).
#[test]
fn om_t4a_in_the_managed_pool() {
    let green: Vec<u8> = [0x00, 0xFF, 0x00, 0xFF].repeat(16);
    let white = vec![0xFFu8; 64];
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::MANAGED, 0);
        let fill: Vec<Vec<u8>> = (0..4u32)
            .map(|l| pattern(t.sub_bytes(l), l as u8 + 1))
            .collect();
        let at: Vec<usize> = (0..4u32)
            .map(|l| write(&t, &mut r, l, 0, &fill[l as usize]))
            .collect();
        assert_eq!(
            [at[1] - at[0], at[2] - at[0], at[3] - at[0]],
            [256, 320, 336]
        );
        write_through_level_0(&t, &mut r, None, 256, &green);
        assert_eq!(sent(&e, &t, 1), Some(green.clone()), "nowait {nowait}");
        assert_eq!(read(&t, &mut r, &e, 1), (at[1], green.clone(), 0));
        write_through_level_0(&t, &mut r, Some([0, 0, 0, 1, 1, 1]), 256, &white);
        assert_eq!(sent(&e, &t, 1), Some(green.clone()), "nowait {nowait}");
        assert_eq!(read(&t, &mut r, &e, 1), (at[1], white.clone(), 0));
        for l in [0u32, 2, 3] {
            let want = (at[l as usize], fill[l as usize].clone(), 0);
            assert_eq!(read(&t, &mut r, &e, l), want, "level {l}");
            assert_eq!(sent(&e, &t, l), Some(fill[l as usize].clone()), "level {l}");
        }
        assert!((0..4).all(|l| kept(&t, l)));
        assert_eq!(readbacks(&e), 0);
    }
}

/// OM-4 and OM-2a (1) in the managed pool: a level locked on its own while level 0 is locked has
/// OM-2's offset from level 0's pointer, shows what was written through that pointer so far
/// (nothing is fetched over it), and still takes what is written through level 0's pointer
/// afterwards; also when the level was locked and unlocked before level 0 was locked. No copy
/// is handed over.
#[test]
fn om_4_a_level_locked_under_level_0() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        // level 1's first lock is the one under level 0
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::MANAGED, 0);
        let (p0, _, _) = t.app_lock(Some(&mut r), 0, None, 0).expect("lock");
        let first = pattern(64, 1);
        let p1 = write(&t, &mut r, 1, 0, &first);
        assert_eq!(p1, p0 as usize + 256);
        assert_eq!(sent(&e, &t, 1), Some(first.clone()));
        assert!(kept(&t, 1));
        let second = pattern(64, 2);
        // SAFETY: level 1 lies 256 bytes after level 0 in the same block (OM-2).
        unsafe { std::ptr::copy_nonoverlapping(second.as_ptr(), p0.add(256), 64) };
        t.unlock(&mut r, 0, None).expect("unlock");
        r.flush();
        assert_eq!(sent(&e, &t, 1), Some(second.clone()));
        assert_eq!(read(&t, &mut r, &e, 1).1, second);
        assert_eq!(read(&t, &mut r, &e, 0).1, vec![0u8; 256]);

        // level 1 was locked and unlocked before level 0 is locked
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::MANAGED, 0);
        write(&t, &mut r, 1, 0, &first);
        assert!(kept(&t, 1));
        let (p0, _, _) = t.app_lock(Some(&mut r), 0, None, 0).expect("lock");
        // SAFETY: as above.
        unsafe { std::ptr::write_bytes(p0.add(256), 0xAB, 8) };
        let (p1, _, _) = t.app_lock(Some(&mut r), 1, None, 0).expect("lock");
        assert_eq!(p1 as usize, p0 as usize + 256);
        // SAFETY: level 1 is locked, 64 bytes.
        let seen = unsafe { std::slice::from_raw_parts(p1, 64) }.to_vec();
        let mut want = first.clone();
        want[..8].fill(0xAB);
        assert_eq!(seen, want, "nowait {nowait}");
        t.unlock(&mut r, 1, None).expect("unlock");
        // SAFETY: as above.
        unsafe { std::ptr::write_bytes(p0.add(256 + 8), 0xCD, 8) };
        want[8..16].fill(0xCD);
        t.unlock(&mut r, 0, None).expect("unlock");
        r.flush();
        assert_eq!(sent(&e, &t, 1), Some(want.clone()));
        assert_eq!(read(&t, &mut r, &e, 1).1, want);
        assert!((0..4).all(|l| kept(&t, l)));
        assert_eq!(readbacks(&e), 0, "nowait {nowait}");
    }
}

/// OM-4 in the managed pool where the other level was locked before level 0: bytes written at
/// its offset through level 0's pointer after its own unlock are its contents, and so are bytes
/// written through its own pointer after level 0's unlock.
#[test]
fn om_4_a_level_locked_before_level_0() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        for level_1_first in [true, false] {
            let (mut r, e) = recorder();
            let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::MANAGED, 0);
            let (p1, _, _) = t.app_lock(Some(&mut r), 1, None, 0).expect("lock");
            let (p0, _, _) = t.app_lock(Some(&mut r), 0, None, 0).expect("lock");
            assert_eq!(p1 as usize, p0 as usize + 256);
            let mut want = pattern(64, 3);
            // SAFETY: level 1 is locked, 64 bytes.
            unsafe { std::ptr::copy_nonoverlapping(want.as_ptr(), p1, 64) };
            let (a, b) = if level_1_first { (1, 0) } else { (0, 1) };
            t.unlock(&mut r, a, None).expect("unlock");
            // SAFETY: the level still locked holds the block (OM-2a (1)); level 1 lies 256
            // bytes after level 0 in it (OM-2).
            unsafe { std::ptr::write_bytes(p0.add(256 + 8), 0xCD, 8) };
            want[8..16].fill(0xCD);
            t.unlock(&mut r, b, None).expect("unlock");
            r.flush();
            let at = format!("nowait {nowait} level 1 first {level_1_first}");
            assert_eq!(sent(&e, &t, 1), Some(want.clone()), "{at}");
            assert_eq!(read(&t, &mut r, &e, 1).1, want, "{at}");
            assert_eq!(read(&t, &mut r, &e, 0).1, vec![0u8; 256], "{at}");
            assert_eq!(readbacks(&e), 0, "{at}");
        }
    }
}

/// OM-5 in the managed pool after the first unlock: a D3DLOCK_DISCARD lock and a lock of a
/// rectangle leave the level's contents what the application last wrote in every row; the copy
/// is kept and nothing is read back.
#[test]
fn om_5_discard_and_rectangle_locks_keep_the_contents() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let first = pattern(1024, 1);
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::MANAGED, 0);
        write(&t, &mut r, 0, 0, &first);
        assert!(kept(&t, 0));
        let second = pattern(1024, 2);
        write(&t, &mut r, 0, lock::DISCARD, &second);
        assert_eq!(read(&t, &mut r, &e, 0).1, second, "nowait {nowait}");
        assert_eq!(read(&t, &mut r, &e, 0).1, second);

        let t = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::MANAGED, 0);
        write(&t, &mut r, 0, 0, &first);
        let (p, pitch, _) = t
            .app_lock(Some(&mut r), 0, Some([4, 4, 0, 8, 8, 1]), 0)
            .expect("lock");
        assert_eq!(pitch, 64);
        let mut want = first.clone();
        for row in 4..8 {
            // SAFETY: rows 4 to 7 of the locked rectangle, 16 bytes each.
            unsafe { std::ptr::write_bytes(p.add((row - 4) * 64), 0xC3, 16) };
            want[row * 64 + 16..row * 64 + 32].fill(0xC3);
        }
        t.unlock(&mut r, 0, None).expect("unlock");
        r.flush();
        assert_eq!(read(&t, &mut r, &e, 0).1, want, "nowait {nowait}");
        assert_eq!(read(&t, &mut r, &e, 0).1, want);
        assert_eq!(sent(&e, &t, 0), Some(want));
        assert!(kept(&t, 0));
        assert_eq!(readbacks(&e), 0, "nothing is read back");
    }
}

/// OM-T2 (OM-2, NEEDS-SOURCE, retained; amended with OM-2a): the levels of a face lie in one
/// block. In the system-memory and scratch pools the whole-level lock pointers of separate
/// locks differ by OM-2's offsets. In the managed pool the offsets are checked through
/// level 0's lock, as OM-T2 states it: a byte written at level 0's pointer plus the offset
/// is what the level's own lock reads.
#[test]
fn om_t2_level_offsets() {
    let cases: [(u32, u32, &[usize]); 3] = [
        (d3dfmt::A8R8G8B8, 8, &[0, 256, 320, 336]),
        (d3dfmt::L8, 4, &[0, 16, 24]),
        (d3dfmt::DXT1, 64, &[0, 2048, 2560, 2688, 2720, 2728, 2736]),
    ];
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        for (f, edge, offsets) in cases {
            let levels = offsets.len() as u32;
            for pool_ in [pool::SYSTEMMEM, pool::SCRATCH] {
                let (mut r, _e) = recorder();
                let t = tex(&mut r, f, edge, edge, levels, pool_, 0);
                let at: Vec<usize> = (0..levels).map(|l| write(&t, &mut r, l, 0, &[])).collect();
                let got: Vec<usize> = at.iter().map(|p| p - at[0]).collect();
                assert_eq!(got, offsets, "{f:#x} pool {pool_}");
            }
            let (mut r, e) = recorder();
            let t = tex(&mut r, f, edge, edge, levels, pool::MANAGED, 0);
            let (p, _, _) = t.app_lock(Some(&mut r), 0, None, 0).expect("lock");
            for (l, &o) in offsets.iter().enumerate() {
                // SAFETY: the first byte of level l, in level 0's block (OM-2).
                unsafe { p.add(o).write(0xA0 + l as u8) };
            }
            t.unlock(&mut r, 0, None).expect("unlock");
            r.flush();
            for l in 0..levels {
                let (_, got, _) = read(&t, &mut r, &e, l);
                assert_eq!(got[0], 0xA0 + l as u8, "{f:#x} level {l}");
                assert!(got[1..].iter().all(|&b| b == 0), "{f:#x} level {l}");
            }
        }
    }
}

/// OM-T2a (OM-2a) without its draw: in the system-memory and scratch pools every level's
/// pointer is the same at a second and a third lock, with a lock of another level between
/// them, for an 8 x 8 A8R8G8B8 texture with 4 levels and an edge-4 L8 cube texture with 3
/// (OM-T3: its faces lie 32 bytes apart, the levels at +16 and +24). The managed pool is in
/// the same loop: its copies are kept, so its pointers do not move either (OM-2a (3) as
/// decided on the Windows record). And OM-T2a's managed case as written: lock, write
/// a pattern, unlock, lock again: the bytes are the pattern in every level.
#[test]
fn om_t2a_lock_pointers_between_locks() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        for pool_ in [pool::SYSTEMMEM, pool::SCRATCH, pool::MANAGED] {
            let (mut r, e) = recorder();
            let flat = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool_, 0);
            let faces = cube(&mut r, d3dfmt::L8, 4, 3, pool_);
            for (t, subs) in [(&flat, 4u32), (&faces, 18)] {
                let first: Vec<usize> = (0..subs).map(|s| write(t, &mut r, s, 0, &[])).collect();
                for round in 0..2 {
                    for s in 0..subs {
                        // a lock of another level in between
                        read(t, &mut r, &e, (s + 1) % subs);
                        let p = write(t, &mut r, s, 0, &[]);
                        let at = format!("pool {pool_} sub {s} round {round}");
                        assert_eq!(p, first[s as usize], "{at}");
                        assert_eq!(read(t, &mut r, &e, s).0, p, "{at}");
                    }
                }
                if subs == 18 {
                    for s in 0..18usize {
                        let want = 32 * (s / 3) + [0, 16, 24][s % 3];
                        assert_eq!(first[s] - first[0], want, "pool {pool_} sub {s}");
                    }
                }
            }
            assert_eq!(readbacks(&e), 0);
        }
        let (mut r, e) = recorder();
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::MANAGED, 0);
        let at: Vec<usize> = (0..4u32)
            .map(|l| write(&t, &mut r, l, 0, &pattern(t.sub_bytes(l), 0x10 + l as u8)))
            .collect();
        for _ in 0..2 {
            for l in 0..4u32 {
                let want = pattern(t.sub_bytes(l), 0x10 + l as u8);
                let at = (at[l as usize], want, 0);
                assert_eq!(read(&t, &mut r, &e, l), at, "level {l} nowait {nowait}");
            }
        }
    }
}

/// OM-T5's last case and OM-5's "as the destination of UpdateSurface or UpdateTexture": the
/// default-pool destination level is sent whole and handed over, the system-memory source still
/// reads its pattern without a read-back at the same address (OM-2a (2)), and a source whose
/// copy was handed over is fetched back for the copy. The device's own rectangle copies into a
/// handed-over level (com.rs copy_rect) keep every row of it.
#[test]
fn om_t5_update_texture_and_update_surface_sources() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let src = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::SYSTEMMEM, 0);
        let dst = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::DEFAULT, 0);
        let first = pattern(1024, 1);
        let p = write(&src, &mut r, 0, 0, &first);
        dst.copy_from_cpu(&mut r, &src, 0, 0, None, true)
            .expect("copy");
        r.flush();
        assert_eq!(sent(&e, &dst, 0), Some(first.clone()));
        assert!(!kept(&dst, 0) && !allocated(&dst));
        assert_eq!(read(&src, &mut r, &e, 0), (p, first.clone(), 0));

        let handed = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::DEFAULT, 0);
        let second = pattern(1024, 2);
        update(&handed, &mut r, 0, &second);
        assert!(!kept(&handed, 0));
        let dst = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::DEFAULT, 0);
        dst.copy_from_cpu(&mut r, &handed, 0, 0, None, true)
            .expect("copy");
        r.flush();
        assert_eq!(sent(&e, &dst, 0), Some(second.clone()), "nowait {nowait}");
        assert_eq!(fetch(&handed, &mut r, &e, 0).0, second);

        // a destination that took two rectangle copies after it was handed over (the device's
        // own locks, which read nothing back, as com.rs copy_rect makes them: the level is
        // handed over again after each): the copy out of it is the whole level, not the
        // rectangles on zeros
        let mut want = second.clone();
        for (i, fill) in [0xA1u8, 0xB2].into_iter().enumerate() {
            let lost = dst.lost(0);
            let (q, pitch, _) = dst.lock(None, 0, Some([4, 4, 8, 8]), 0).expect("lock");
            assert_eq!(pitch, 64);
            for row in 4..8 {
                // SAFETY: rows 4 to 7 of the locked rectangle, 16 bytes each.
                unsafe { std::ptr::write_bytes(q.add((row - 4) * 64), fill, 16) };
                want[row * 64 + 16..row * 64 + 32].fill(fill);
            }
            dst.unlock(&mut r, 0, None).expect("unlock");
            if lost {
                dst.release_subs([0]);
            }
            r.flush();
            assert!(lost && !kept(&dst, 0), "rectangle {i}");
            assert_eq!(sent(&e, &dst, 0), Some(want.clone()), "rectangle {i}");
        }
        let out = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::DEFAULT, 0);
        out.copy_from_cpu(&mut r, &dst, 0, 0, None, false)
            .expect("copy");
        r.flush();
        assert_eq!(sent(&e, &out, 0), Some(want.clone()), "nowait {nowait}");
        assert_eq!(fetch(&dst, &mut r, &e, 0).0, want, "nowait {nowait}");

        // a source level that was never written copies as zeros
        let empty = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::SYSTEMMEM, 0);
        let dst = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::DEFAULT, 0);
        dst.copy_from_cpu(&mut r, &empty, 0, 0, None, false)
            .expect("copy");
        r.flush();
        assert_eq!(sent(&e, &dst, 0), Some(vec![0u8; 1024]));
    }
}

/// OM-2a (1) for the device's own lock ([\`Image::lock\`], the lock GetDC and copy_rect take):
/// the memory of a default-pool cube texture goes only once every face was handed over and none
/// is locked, so the pointer that lock holds stays valid while UpdateSurface hands the other
/// faces over, at OM-3's offset from where they lie. Its unlock hands nothing over;
/// release_subs does, as after UpdateSurface's rectangle copy, and the faces come back bit for
/// bit from the executor afterwards.
#[test]
fn the_block_stays_while_a_face_is_locked() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let t = cube(&mut r, d3dfmt::A8R8G8B8, 8, 1, pool::DEFAULT);
        let (p5, _, _) = t.lock(Some(&mut r), 5, None, 0).expect("lock");
        let base = t.cpu.lock().unwrap().base_ptr().expect("block") as usize;
        assert_eq!(p5 as usize - base, 5 * 256, "OM-3");
        for face in 0..5u32 {
            update(&t, &mut r, face, &pattern(256, face as u8));
            assert!(!kept(&t, face), "face {face}");
        }
        assert!(kept(&t, 5) && allocated(&t), "face 5 is locked");
        let last = pattern(256, 9);
        // SAFETY: face 5 is locked, 256 bytes, and its block was not given back.
        unsafe { std::ptr::copy_nonoverlapping(last.as_ptr(), p5, 256) };
        t.unlock(&mut r, 5, None).expect("unlock");
        r.flush();
        assert_eq!(sent(&e, &t, 5), Some(last.clone()));
        assert!(kept(&t, 5), "an unlock hands nothing over");
        t.release_subs([5]);
        assert!(!allocated(&t), "every face handed over, none locked");
        for face in 0..5u32 {
            let (got, _) = fetch(&t, &mut r, &e, face);
            assert_eq!(got, pattern(256, face as u8), "face {face}");
        }
        assert_eq!(fetch(&t, &mut r, &e, 5).0, last, "nowait {nowait}");
        assert!(allocated(&t));
    }
}

/// An autogenerated default-pool texture as the destination of UpdateTexture: level 0 is its only
/// level for the application (OM-4), which can lock none of them; level 0 is handed over like a
/// single-level texture's, and the memory goes although the generated levels were never handed
/// over.
#[test]
fn an_autogenerated_texture_hands_level_0_over() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let auto = usage::AUTOGENMIPMAP;
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 0, pool::DEFAULT, auto);
        assert!(t.autogen && t.levels == 4 && !t.lock_ok);
        let want = pattern(256, 4);
        update(&t, &mut r, 0, &want);
        assert!(!kept(&t, 0) && !allocated(&t));
        assert_eq!(fetch(&t, &mut r, &e, 0), (want, 1), "nowait {nowait}");
        for sub in [0, 1] {
            assert_eq!(
                t.app_lock(Some(&mut r), sub, None, 0).err(),
                Some(D3DERR_INVALIDCALL),
                "level {sub}"
            );
        }
    }
}

/// The managed pool (OM-2a (3) as decided on the Windows record): no copy is ever
/// handed over. A single-level texture, a cube texture and an autogenerated one keep their
/// copies through locks, a write through level 0 and a copy into them; no lock reads back,
/// and every lock returns the level's first pointer.
#[test]
fn a_managed_texture_keeps_every_copy() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let auto = usage::AUTOGENMIPMAP;
        let one = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::MANAGED, 0);
        let faces = cube(&mut r, d3dfmt::DXT1, 8, 1, pool::MANAGED);
        let autogen = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 0, pool::MANAGED, auto);
        for (t, subs) in [(&one, 1u32), (&faces, 6), (&autogen, 1)] {
            let want: Vec<Vec<u8>> = (0..subs)
                .map(|s| pattern(t.sub_bytes(s), s as u8 + 1))
                .collect();
            let first: Vec<usize> = (0..subs)
                .map(|s| write(t, &mut r, s, 0, &want[s as usize]))
                .collect();
            assert!((0..subs).all(|s| kept(t, s)) && allocated(t));
            for _ in 0..3 {
                for s in 0..subs {
                    let (p, w) = (first[s as usize], want[s as usize].clone());
                    assert_eq!(read(t, &mut r, &e, s), (p, w, 0), "sub {s} nowait {nowait}");
                    assert_eq!(sent(&e, t, s), Some(want[s as usize].clone()), "sub {s}");
                }
            }
        }
        // as the destination of a copy that hands default-pool levels over
        let src = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::SYSTEMMEM, 0);
        let bytes = pattern(1024, 7);
        write(&src, &mut r, 0, 0, &bytes);
        let p = read(&one, &mut r, &e, 0).0;
        one.copy_from_cpu(&mut r, &src, 0, 0, None, true)
            .expect("copy");
        r.flush();
        assert!(kept(&one, 0) && !one.lost(0));
        assert_eq!(read(&one, &mut r, &e, 0), (p, bytes, 0), "nowait {nowait}");
        assert_eq!(readbacks(&e), 0);
    }
}

/// OM-5 with OM-4a in the managed pool: a D3DLOCK_DISCARD lock of a rectangle of a filled level
/// leaves the rest of the level what it was, so a later lock of level 0, whole or with a
/// rectangle, neither sends nor shows a level of zeros. Nothing is read back.
#[test]
fn om_5_a_discard_rectangle_keeps_the_rest_of_the_level() {
    let corner = Some([0, 0, 0, 1, 1, 1]);
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        for rect in [None, corner] {
            let (mut r, e) = recorder();
            let (t, fill) = filled(&mut r, pool::MANAGED);
            let (p, _, _) = t
                .app_lock(Some(&mut r), 1, corner, lock::DISCARD)
                .expect("lock");
            // SAFETY: the first texel of level 1, which is locked.
            unsafe { std::ptr::write_bytes(p, 0xEE, 4) };
            t.unlock(&mut r, 1, None).expect("unlock");
            r.flush();
            let mut want = fill[1].clone();
            want[..4].fill(0xEE);
            assert_eq!(sent(&e, &t, 1), Some(want.clone()), "nowait {nowait}");
            write_through_level_0(&t, &mut r, rect, 0, &[]);
            assert_eq!(sent(&e, &t, 1), Some(want.clone()), "nowait {nowait}");
            assert_eq!(read(&t, &mut r, &e, 1).1, want, "nowait {nowait} {rect:?}");
            assert_eq!(
                read(&t, &mut r, &e, 2).1,
                fill[2],
                "nowait {nowait} {rect:?}"
            );
            assert_eq!(readbacks(&e), 0, "nowait {nowait} {rect:?}");
        }
    }
}

/// OM-T2b (OM-2b, which settles LIC-O-4) without its draw, on a managed and a system-memory 8 x 8
/// A8R8G8B8 texture with 4 levels, each level filled through its own lock with its own colour.
/// A whole-level lock of level 0 with flags 0, one with the rectangle (0, 0, 1, 1) and one with
/// D3DLOCK_READONLY each show levels 1, 2 and 3 at offsets 256, 320 and 336 (OM-2b (1)). A lock
/// of level 1 shows level 0 at -256 and levels 2 and 3 at +64 and +80, and 16 bytes written at
/// +64 under it are what level 2's own lock returns after the unlock (OM-2b (3); nothing is
/// asserted about what the executor holds of level 2). No copy is handed over and no lock reads
/// back.
#[test]
fn om_t2b_other_levels_through_a_locked_level() {
    let offsets = [0usize, 256, 320, 336];
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        for pool_ in [pool::MANAGED, pool::SYSTEMMEM] {
            let (mut r, e) = recorder();
            let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool_, 0);
            let colour: Vec<Vec<u8>> = (0..4u32)
                .map(|l| {
                    [0x10 * (l as u8 + 1), 0x20 + l as u8, 0x30, 0xFF].repeat(t.sub_bytes(l) / 4)
                })
                .collect();
            for l in 0..4u32 {
                write(&t, &mut r, l, 0, &colour[l as usize]);
            }
            let locks = [
                (None, 0),
                (Some([0, 0, 0, 1, 1, 1]), 0),
                (None, lock::READONLY),
            ];
            for (rect, flags) in locks {
                let at = format!("pool {pool_} nowait {nowait} {rect:?} {flags:#x}");
                let (p, _, _) = t.app_lock(Some(&mut r), 0, rect, flags).expect("lock");
                for l in 1..4usize {
                    // SAFETY: level l lies at OM-2's offset in level 0's block, which is locked.
                    let got =
                        unsafe { std::slice::from_raw_parts(p.add(offsets[l]), colour[l].len()) };
                    assert_eq!(got, colour[l], "{at} level {l}");
                }
                t.unlock(&mut r, 0, None).expect("unlock");
                r.flush();
            }
            let at = format!("pool {pool_} nowait {nowait}");
            let (p1, _, _) = t.app_lock(Some(&mut r), 1, None, 0).expect("lock");
            // SAFETY: the face's levels are one block that stays while level 1 is locked
            // (OM-2a (1)): level 0 lies 256 bytes before level 1, levels 2 and 3 64 and 80 after.
            let (l0, l2, l3) = unsafe {
                (
                    std::slice::from_raw_parts(p1.sub(256), 256).to_vec(),
                    std::slice::from_raw_parts(p1.add(64), 16).to_vec(),
                    std::slice::from_raw_parts(p1.add(80), 4).to_vec(),
                )
            };
            assert_eq!(
                [l0, l2, l3],
                [colour[0].clone(), colour[2].clone(), colour[3].clone()],
                "{at}"
            );
            let written = pattern(16, 0x61);
            // SAFETY: level 2's 16 bytes, 64 bytes after level 1 in the locked block.
            unsafe { std::ptr::copy_nonoverlapping(written.as_ptr(), p1.add(64), 16) };
            t.unlock(&mut r, 1, None).expect("unlock");
            r.flush();
            assert_eq!(
                read(&t, &mut r, &e, 2).1,
                written,
                "{at}: level 2's own lock"
            );
            for l in [0u32, 1, 3] {
                let (_, got, _) = read(&t, &mut r, &e, l);
                assert_eq!(got, colour[l as usize], "{at} level {l}");
            }
            assert!((0..4).all(|l| kept(&t, l)), "{at}");
            assert_eq!(readbacks(&e), 0, "{at}");
        }
    }
}

/// OM-4a in the managed pool where the other level is locked on its own, read-only, across level
/// 0's whole-level lock: what is written at its offset through level 0's pointer reaches the
/// executor at level 0's unlock, although the level's own unlock sends nothing.
#[test]
fn om_4a_a_level_still_locked_at_the_unlock_of_level_0() {
    let green: Vec<u8> = [0x00, 0xFF, 0x00, 0xFF].repeat(16);
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::MANAGED, 0);
        let (p1, _, _) = t
            .app_lock(Some(&mut r), 1, None, lock::READONLY)
            .expect("lock");
        write_through_level_0(&t, &mut r, None, 256, &green);
        assert_eq!(sent(&e, &t, 1), Some(green.clone()), "nowait {nowait}");
        assert!(kept(&t, 1));
        // SAFETY: level 1 is locked, 64 bytes.
        assert_eq!(unsafe { std::slice::from_raw_parts(p1, 64) }, green);
        t.unlock(&mut r, 1, None).expect("unlock");
        r.flush();
        assert_eq!(read(&t, &mut r, &e, 1).1, green, "nowait {nowait}");
        assert_eq!(readbacks(&e), 0);
    }
}

/// OM-4 and OM-4a in a managed cube texture with three levels, through level 0 of a face that is
/// not the first: the bytes become that face's level 1 and no other face's, and a lock with a
/// rectangle as the texture's first lock of that level 0 sends nothing of level 1.
#[test]
fn om_4_a_chain_of_a_cube_face() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        for first_with_a_rectangle in [false, true] {
            let (mut r, e) = recorder();
            let t = cube(&mut r, d3dfmt::A8R8G8B8, 8, 3, pool::MANAGED);
            // face 2 (+Y): subresources 6, 7, 8; level 1 lies 256 bytes after level 0
            let rect = first_with_a_rectangle.then_some([0, 0, 0, 1, 1, 1]);
            let (p, _, _) = t.app_lock(Some(&mut r), 6, rect, 0).expect("lock");
            // SAFETY: level 1 of the face follows its level 0 in one block (OM-2).
            unsafe { std::ptr::write_bytes(p.add(256), 0x5A, 64) };
            t.unlock(&mut r, 6, None).expect("unlock");
            r.flush();
            let at = format!("nowait {nowait} rectangle {first_with_a_rectangle}");
            if first_with_a_rectangle {
                assert_eq!(sent(&e, &t, 7), None, "{at}");
            } else {
                assert_eq!(sent(&e, &t, 7), Some(vec![0x5A; 64]), "{at}");
            }
            assert!(kept(&t, 7), "{at}");
            assert_eq!(read(&t, &mut r, &e, 7).1, vec![0x5Au8; 64], "{at}");
            for sub in [1u32, 4, 10] {
                assert_eq!(sent(&e, &t, sub), None, "{at} sub {sub}");
                let (_, got, n) = read(&t, &mut r, &e, sub);
                assert_eq!((got, n), (vec![0u8; 64], 0), "{at} sub {sub}");
            }
            // a whole-level lock of that level 0 sends it
            write(&t, &mut r, 6, 0, &[]);
            assert_eq!(sent(&e, &t, 7), Some(vec![0x5A; 64]), "{at}");
            assert_eq!(read(&t, &mut r, &e, 7).1, vec![0x5Au8; 64], "{at}");
            assert_eq!(readbacks(&e), 0, "{at}");
        }
    }
}

/// OM-4 for the source of UpdateTexture: a system-memory chain filled through level 0's
/// pointer copies out the bytes written at each level's offset, not zeros, although no
/// level but level 0 was ever locked.
#[test]
fn om_4_a_system_memory_chain_is_a_source() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        for pool_ in [pool::SYSTEMMEM, pool::SCRATCH] {
            let (mut r, e) = recorder();
            let src = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool_, 0);
            let dst = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::DEFAULT, 0);
            write_through_level_0(&src, &mut r, None, 256, &[0x7F; 64]);
            for (l, want) in [(1u32, vec![0x7Fu8; 64]), (2, vec![0u8; 16])] {
                dst.copy_from_cpu(&mut r, &src, l, l, None, true)
                    .expect("copy");
                r.flush();
                assert_eq!(sent(&e, &dst, l), Some(want), "pool {pool_} level {l}");
            }
            assert_eq!(read(&src, &mut r, &e, 1).1, vec![0x7Fu8; 64]);
        }
    }
}

/// OM-2a and OM-5 for default-pool surfaces the application can lock (Image::hands_over: never
/// handed over): an offscreen plain surface and a render target created lockable. The copy and
/// its memory stay after the first unlock, so a pointer kept past that unlock still points into
/// the surface's memory; later locks return the same pointer and read nothing back. A render
/// target created without the flag cannot be locked.
#[test]
fn a_lockable_default_pool_surface_keeps_its_copy() {
    let surfaces = [
        (ImageKind::Offscreen, false),
        (ImageKind::RenderTarget, true),
    ];
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        for (kind, flag) in surfaces {
            let (mut r, e) = recorder();
            let size = (16, 16);
            let t = image(
                &mut r,
                kind,
                d3dfmt::A8R8G8B8,
                size,
                1,
                pool::DEFAULT,
                0,
                flag,
            );
            let at = format!("{kind:?} nowait {nowait}");
            assert!(t.lock_ok, "{at}");
            let want = pattern(1024, 6);
            let p = write(&t, &mut r, 0, 0, &want);
            assert!(
                kept(&t, 0) && allocated(&t),
                "{at}: kept after the first unlock"
            );
            assert_eq!(sent(&e, &t, 0), Some(want.clone()), "{at}");
            for _ in 0..3 {
                assert_eq!(read(&t, &mut r, &e, 0), (p, want.clone(), 0), "{at}");
            }
            let next = pattern(1024, 7);
            assert_eq!(write(&t, &mut r, 0, 0, &next), p, "{at}");
            assert!(kept(&t, 0) && allocated(&t), "{at}");
            assert_eq!(sent(&e, &t, 0), Some(next.clone()), "{at}");
            assert_eq!(read(&t, &mut r, &e, 0), (p, next, 0), "{at}");
            assert_eq!(readbacks(&e), 0, "{at}");
        }
        let (mut r, _e) = recorder();
        let rt = image(
            &mut r,
            ImageKind::RenderTarget,
            d3dfmt::A8R8G8B8,
            (16, 16),
            1,
            pool::DEFAULT,
            0,
            false,
        );
        assert!(!rt.lock_ok);
        assert_eq!(
            rt.app_lock(Some(&mut r), 0, None, 0).err(),
            Some(D3DERR_INVALIDCALL)
        );
    }
}

/// A recorder whose stream is broken: every read-back through it fails at once, as a fetch
/// does when the executor is gone or does not answer.
fn broken() -> Recorder {
    let (mut r, _e) = recorder();
    r.break_stream();
    r
}

/// OM-5 when the fetch of a handed-over level fails, on the destination of UpdateSurface in a
/// default-pool texture: a copy out of it ([\`Image::source_bytes\`], and copy_from_cpu with it
/// as the source) is refused and the level stays not current, so nothing copies or uploads the
/// block's zeros as the level's. Once the executor answers again a copy out returns the bytes
/// copied in.
#[test]
fn a_failed_fetch_refuses_the_copy_out() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let mut bad = broken();
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::DEFAULT, 0);
        let want = pattern(1024, 3);
        update(&t, &mut r, 0, &want);
        assert!(!kept(&t, 0));
        for i in 0..2 {
            assert_eq!(
                t.source_bytes(&mut bad, 0),
                Err(D3DERR_INVALIDCALL),
                "nowait {nowait} copy {i}"
            );
            assert!(!kept(&t, 0), "nowait {nowait} copy {i}");
        }
        let dst = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::DEFAULT, 0);
        assert_eq!(
            dst.copy_from_cpu(&mut bad, &t, 0, 0, None, true).err(),
            Some(D3DERR_INVALIDCALL)
        );
        assert!(!kept(&dst, 0) && !kept(&t, 0));
        assert_eq!(sent(&e, &dst, 0), None);
        assert_eq!(sent(&e, &t, 0), Some(want.clone()));
        // the executor answers: the copy is fetched and kept
        assert_eq!(
            fetch(&t, &mut r, &e, 0),
            (want.clone(), 1),
            "nowait {nowait}"
        );
        assert!(kept(&t, 0));

        // a later copy out: the copy has seen every executor write, so nothing is fetched and
        // the broken stream does not matter (OM-2b (3), OM-4a; with the switch off too)
        let again = t.source_bytes(&mut bad, 0);
        assert_eq!(again, Ok(Some(want.clone())), "nowait {nowait}");
        dst.copy_from_cpu(&mut r, &t, 0, 0, None, true)
            .expect("copy");
        r.flush();
        assert_eq!(sent(&e, &dst, 0), Some(want.clone()), "nowait {nowait}");
        assert_eq!(fetch(&t, &mut r, &e, 0).0, want, "nowait {nowait}");
    }
}

/// The same for a chain filled as UpdateTexture fills it: a copy out of any of its handed-over
/// levels with the broken stream is refused and leaves every level not current and the
/// executor's levels as they were; with a working stream each level copies out what was copied
/// in, also into another texture as UpdateTexture copies.
#[test]
fn a_failed_fetch_of_a_chain_level_refuses_its_copy() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let mut bad = broken();
        let (t, fill) = filled(&mut r, pool::DEFAULT);
        assert!((0..4).all(|l| !kept(&t, l)) && !allocated(&t));
        for l in 0..4u32 {
            assert_eq!(
                t.source_bytes(&mut bad, l),
                Err(D3DERR_INVALIDCALL),
                "nowait {nowait} level {l}"
            );
        }
        for l in 0..4u32 {
            assert!(!kept(&t, l), "level {l}");
            assert_eq!(sent(&e, &t, l), Some(fill[l as usize].clone()), "level {l}");
        }
        let out = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::DEFAULT, 0);
        for l in 0..4u32 {
            out.copy_from_cpu(&mut r, &t, l, l, None, false)
                .expect("copy");
        }
        out.release_subs(0..4);
        r.flush();
        for l in 0..4u32 {
            assert_eq!(
                sent(&e, &out, l),
                Some(fill[l as usize].clone()),
                "level {l}"
            );
            assert_eq!(fetch(&t, &mut r, &e, l).0, fill[l as usize], "level {l}");
        }
    }
}

/// GetDC's lock (com.rs get_dc takes [\`Image::lock\`], the device's own lock, with the device's
/// recorder) on a handed-over level whose fetch fails: D3DERR_INVALIDCALL, the level stays not
/// current and stays unlocked; with a working recorder the lock returns the bytes copied in. By
/// OL-3, GetDC through COM refuses a level of a default-pool texture that is not dynamic, so
/// this is the device's lock path, not an application call.
#[test]
fn a_failed_fetch_refuses_the_device_lock_of_get_dc() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let mut bad = broken();
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 16, 16, 1, pool::DEFAULT, 0);
        let want = pattern(1024, 8);
        update(&t, &mut r, 0, &want);
        assert!(!kept(&t, 0));
        for flags in [0, lock::READONLY] {
            let at = format!("nowait {nowait} {flags:#x}");
            assert_eq!(
                t.lock(Some(&mut bad), 0, None, flags).err(),
                Some(D3DERR_INVALIDCALL),
                "{at}"
            );
            assert!(!kept(&t, 0) && !t.is_locked(), "{at}");
        }
        assert_eq!(sent(&e, &t, 0), Some(want.clone()));
        let (p, pitch, _) = t.lock(Some(&mut r), 0, None, 0).expect("lock");
        assert_eq!(pitch, 64);
        // SAFETY: the whole level is locked, 1024 bytes.
        let got = unsafe { std::slice::from_raw_parts(p, 1024) }.to_vec();
        assert_eq!(got, want, "nowait {nowait}");
        t.unlock(&mut r, 0, None).expect("unlock");
        r.flush();
        assert_eq!(sent(&e, &t, 0), Some(want.clone()));
        assert_eq!(fetch(&t, &mut r, &e, 0).0, want, "nowait {nowait}");
    }
}

/// A copy into a rectangle of a handed-over level of a chain by the device's own lock, which
/// fetches nothing (UpdateSurface with a rectangle, UpdateTexture of a dirty region: com.rs
/// copy_rect): the level is handed over again after it, so the copy never counts as current
/// with rows it does not hold, and a later copy out of the level fetches it whole.
#[test]
fn a_rectangle_copy_into_a_handed_over_level_of_a_chain() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let (t, fill) = filled(&mut r, pool::DEFAULT);
        let mut want = fill[1].clone();
        for (i, v) in [0xA1u8, 0xB2].into_iter().enumerate() {
            // as com.rs copy_rect does
            let lost = t.lost(1);
            assert!(lost, "copy {i}");
            let x = i as u32;
            let (q, pitch, _) = t.lock(None, 1, Some([x, 0, x + 1, 1]), 0).expect("lock");
            assert_eq!(pitch, 16);
            // SAFETY: the one texel of the locked rectangle.
            unsafe { std::ptr::write_bytes(q, v, 4) };
            want[4 * i..4 * i + 4].fill(v);
            t.unlock(&mut r, 1, None).expect("unlock");
            if lost {
                t.release_subs([1]);
            }
            r.flush();
            assert!(!kept(&t, 1), "copy {i}");
            assert_eq!(sent(&e, &t, 1), Some(want.clone()), "copy {i}");
        }
        assert_eq!(
            fetch(&t, &mut r, &e, 1),
            (want.clone(), 1),
            "nowait {nowait}"
        );
        for l in [0u32, 2, 3] {
            assert_eq!(fetch(&t, &mut r, &e, l).0, fill[l as usize], "level {l}");
        }
    }
}

/// No index an application or a caller can pass reaches a panic (the build aborts on one):
/// subresources beyond the texture in every entry point of the hand-over.
#[test]
fn hand_over_entry_points_take_any_index() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, _e) = recorder();
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 2, pool::DEFAULT, 0);
        let other = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 2, pool::DEFAULT, 0);
        for sub in [2, 3, 0x7fff_ffff, u32::MAX] {
            assert_eq!(
                t.app_lock(Some(&mut r), sub, None, 0).err(),
                Some(D3DERR_INVALIDCALL)
            );
            let _ = t.unlock(&mut r, sub, None);
            t.release_subs([sub]);
            t.upload(&mut r, sub, None, None);
            assert_eq!(t.source_bytes(&mut r, sub), Ok(None));
            assert!(!t.lost(sub));
            assert!(other.copy_from_cpu(&mut r, &t, sub, 0, None, true).is_err());
            assert!(other.copy_from_cpu(&mut r, &t, 0, sub, None, true).is_err());
            assert!(!t.sent_whole(sub));
        }
        r.flush();
    }
}

/// OM-2b (3) and OM-4a once the executor has written the texture (the review of 13 Nov
/// 2026): a level is read back only when the executor's copy of it is newer than the copy the
/// application writes. On a managed 8 x 8 `A8R8G8B8` texture with 4 levels, after a write
/// into the whole image and one read-back of each level, bytes left in level 1 by a rectangle
/// lock of level 0 and bytes written into level 2 through level 1's pointer are what those
/// levels' own locks return, with no read-back; a write into level 3 alone makes only level 3's
/// next lock read back. Before the fix every lock after the first write read its level back,
/// over those bytes, with VMMATE_D3D9_LOCK_NOWAIT off.
#[test]
fn om_2b_a_level_the_executor_did_not_write_again_is_not_read_back() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::MANAGED, 0);
        assert_ne!(t.id, 0, "a managed texture has an executor copy");
        for l in 0..4u32 {
            write(&t, &mut r, l, 0, &pattern(t.sub_bytes(l), 0x10 + l as u8));
        }
        t.gpu_newer.store(true, Ordering::Relaxed);
        for l in 0..4u32 {
            assert_eq!(read(&t, &mut r, &e, l).2, 1, "level {l} nowait {nowait}");
        }
        let left = pattern(16, 0xa0);
        write_through_level_0(&t, &mut r, Some([0, 0, 0, 1, 1, 1]), 256, &left);
        let (_, l1, n) = read(&t, &mut r, &e, 1);
        assert_eq!((&l1[..16], n), (&left[..], 0), "level 1 nowait {nowait}");
        let through = pattern(16, 0xc0);
        let (p1, _, _) = t.app_lock(Some(&mut r), 1, None, 0).expect("lock");
        // SAFETY: level 2 lies 64 bytes after level 1 in the block (OM-2), which is locked.
        unsafe { std::ptr::copy_nonoverlapping(through.as_ptr(), p1.add(64), 16) };
        t.unlock(&mut r, 1, None).expect("unlock");
        r.flush();
        let (_, l2, n) = read(&t, &mut r, &e, 2);
        assert_eq!((&l2[..16], n), (&through[..], 0), "level 2 nowait {nowait}");
        t.gpu_wrote(3);
        for l in 0..3u32 {
            assert_eq!(read(&t, &mut r, &e, l).2, 0, "level {l} nowait {nowait}");
        }
        assert_eq!(read(&t, &mut r, &e, 3).2, 1, "level 3 nowait {nowait}");
        assert_eq!(
            read(&t, &mut r, &e, 3).2,
            0,
            "level 3 again nowait {nowait}"
        );
    }
}

/// OM-4a's read-back at a lock of level 0: a mapped level whose
/// copy was never current is read back when the executor wrote it, and only then. On a managed
/// chain whose levels were never locked, after an executor write into level 2 alone, the first
/// lock of level 0 reads level 2 back and nothing else; the next reads nothing.
#[test]
fn om_4a_a_mapped_level_never_current_is_read_back_at_level_0s_lock() {
    for nowait in NOWAIT {
        let _s = Switches::set(nowait, false);
        let (mut r, e) = recorder();
        let t = tex(&mut r, d3dfmt::A8R8G8B8, 8, 8, 4, pool::MANAGED, 0);
        t.gpu_wrote(2);
        assert_eq!(read(&t, &mut r, &e, 0).2, 1, "nowait {nowait}");
        assert_eq!(read(&t, &mut r, &e, 0).2, 0, "nowait {nowait}");
        assert_eq!(read(&t, &mut r, &e, 2).2, 0, "nowait {nowait}");
    }
}

/// A lock as the application's LockRect makes it: OL-5b's dirty region with the lock (com.rs
/// lock_rect), `bytes` written from the level's first byte, then the unlock.
fn lock_rect_dirty(t: &Image, r: &mut Recorder, sub: u32, flags: u32, bytes: &[u8]) {
    let (p, _, _) = t.app_lock(Some(&mut *r), sub, None, flags).expect("lock");
    t.lock_dirty(sub, flags, None);
    if flags & lock::READONLY == 0 {
        assert!(bytes.len() <= t.sub_bytes(sub));
        // SAFETY: the whole level is mapped, and `bytes` is no longer than it.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()) };
    }
    t.unlock(r, sub, None).expect("unlock");
    r.flush();
}

fn colour(n: usize, argb: u32) -> Vec<u8> {
    argb.to_le_bytes().iter().copied().cycle().take(n).collect()
}

const RED: u32 = 0xffff_0000;
const BLUE: u32 = 0xff00_00ff;
const GREEN: u32 = 0xff00_ff00;

/// UpdateTexture of `s` into `d` from `s`'s level 0 (com.rs update_texture's copies).
fn update_texture(r: &mut Recorder, s: &Image, d: &Image) {
    crate::d3d9::com::update_texture_images(r, s, d, 0, None).expect("UpdateTexture");
    r.flush();
}

/// The texel at (x, y) of what the executor holds of `sub` (4 bytes per texel).
fn texel(e: &Exec, t: &Image, sub: u32, x: usize, y: usize) -> u32 {
    let (row, level) = e
        .lock()
        .unwrap()
        .levels
        .get(&(t.id, sub))
        .cloned()
        .expect("level");
    let at = y * row + x * 4;
    u32::from_le_bytes(level[at..at + 4].try_into().unwrap())
}

/// OL-T5c (OL-5b (a), (b), added 13 Nov 2026, LIC-O-9) without its draw: an 8 x 8 system-memory
/// source and a default-pool destination made red by a first update from another source.
/// (a) A new source's first lock writes blue under D3DLOCK_NO_DIRTY_UPDATE: a new texture is
/// dirty as a whole, so the destination is blue. (b) A two-level source after a copy, both
/// levels filled blue under D3DLOCK_NO_DIRTY_UPDATE and level 1 locked with flags 0, whole and
/// with the rectangle (2, 2, 4, 4), nothing written: both levels of the destination are still
/// red, inside and outside the rectangle (amended 13 Nov 2026, OL-5b (b) from Windows run 20:
/// level 0 blue and level 1 green, the retained answer, stood here). A one-level
/// source after a copy, filled blue under D3DLOCK_NO_DIRTY_UPDATE and then locked read-only:
/// the destination stays red.
#[test]
fn ol_t5c_dirty_state_of_new_sources_and_lower_levels() {
    let nd = lock::NO_DIRTY_UPDATE;
    for levels in [1u32, 2] {
        let (mut r, e) = recorder();
        let d = tex(&mut r, d3dfmt::X8R8G8B8, 8, 8, levels, pool::DEFAULT, 0);
        let red = tex(&mut r, d3dfmt::X8R8G8B8, 8, 8, levels, pool::SYSTEMMEM, 0);
        for l in 0..levels {
            lock_rect_dirty(&red, &mut r, l, 0, &colour(red.sub_bytes(l), RED));
        }
        update_texture(&mut r, &red, &d);
        assert_eq!(texel(&e, &d, 0, 1, 1), RED, "levels {levels}");
        // (a)
        let s = tex(&mut r, d3dfmt::X8R8G8B8, 8, 8, levels, pool::SYSTEMMEM, 0);
        lock_rect_dirty(&s, &mut r, 0, nd, &colour(s.sub_bytes(0), BLUE));
        update_texture(&mut r, &s, &d);
        assert_eq!(texel(&e, &d, 0, 1, 1), BLUE, "(a) levels {levels}");
        assert_eq!(texel(&e, &d, 0, 6, 6), BLUE, "(a) levels {levels}");
    }
    // (b)
    let (mut r, e) = recorder();
    let d = tex(&mut r, d3dfmt::X8R8G8B8, 8, 8, 2, pool::DEFAULT, 0);
    let s = tex(&mut r, d3dfmt::X8R8G8B8, 8, 8, 2, pool::SYSTEMMEM, 0);
    for l in 0..2 {
        lock_rect_dirty(&s, &mut r, l, 0, &colour(s.sub_bytes(l), RED));
    }
    update_texture(&mut r, &s, &d);
    for l in 0..2 {
        lock_rect_dirty(&s, &mut r, l, nd, &colour(s.sub_bytes(l), BLUE));
    }
    lock_rect_dirty(&s, &mut r, 1, 0, &[]);
    let b = Some([2, 2, 0, 4, 4, 1]);
    s.app_lock(Some(&mut r), 1, b, 0).expect("lock");
    s.lock_dirty(1, 0, crate::d3d9::com::locked_region(&s, 1, b));
    s.unlock(&mut r, 1, None).expect("unlock");
    r.flush();
    update_texture(&mut r, &s, &d);
    for (l, x, y) in [(0, 1, 1), (0, 6, 6), (1, 0, 0), (1, 3, 3)] {
        assert_eq!(texel(&e, &d, l, x, y), RED, "(b) level {l} ({x}, {y})");
    }
    // a read-only lock makes nothing dirty
    let (mut r, e) = recorder();
    let d = tex(&mut r, d3dfmt::X8R8G8B8, 8, 8, 1, pool::DEFAULT, 0);
    let s = tex(&mut r, d3dfmt::X8R8G8B8, 8, 8, 1, pool::SYSTEMMEM, 0);
    lock_rect_dirty(&s, &mut r, 0, 0, &colour(s.sub_bytes(0), RED));
    update_texture(&mut r, &s, &d);
    lock_rect_dirty(&s, &mut r, 0, nd, &colour(s.sub_bytes(0), BLUE));
    lock_rect_dirty(&s, &mut r, 0, lock::READONLY, &[]);
    update_texture(&mut r, &s, &d);
    assert_eq!(texel(&e, &d, 0, 1, 1), RED, "read-only");
}

/// OL-T5e (OL-5b, added 13 Nov 2026 from Windows run 17) without its draw: an 8 x 8
/// system-memory source and a default-pool destination, red through a lock and copied, then
/// blue under D3DLOCK_NO_DIRTY_UPDATE. Two dirty rectangles are copied as two: (1, 1) and
/// (6, 6) blue, (6, 1) and (1, 6) red. A rectangle lock of level 0 with flags 0 writing green
/// makes that rectangle dirty and nothing else: (6, 6) green, (1, 1) red. On two levels, the
/// part of level 1 that corresponds to the rectangle and only that part is copied.
#[test]
fn ol_t5e_dirty_rectangles_are_kept_apart() {
    let nd = lock::NO_DIRTY_UPDATE;
    let pair = |levels: u32| {
        let (mut r, e) = recorder();
        let d = tex(&mut r, d3dfmt::X8R8G8B8, 8, 8, levels, pool::DEFAULT, 0);
        let s = tex(&mut r, d3dfmt::X8R8G8B8, 8, 8, levels, pool::SYSTEMMEM, 0);
        for l in 0..levels {
            lock_rect_dirty(&s, &mut r, l, 0, &colour(s.sub_bytes(l), RED));
        }
        update_texture(&mut r, &s, &d);
        for l in 0..levels {
            lock_rect_dirty(&s, &mut r, l, nd, &colour(s.sub_bytes(l), BLUE));
        }
        (r, e, s, d)
    };
    let (mut r, e, s, d) = pair(1);
    s.add_dirty(0, Some([0, 0, 0, 4, 4, 1]));
    s.add_dirty(0, Some([4, 4, 0, 8, 8, 1]));
    update_texture(&mut r, &s, &d);
    assert_eq!(texel(&e, &d, 0, 1, 1), BLUE, "first");
    assert_eq!(texel(&e, &d, 0, 6, 6), BLUE, "second");
    assert_eq!(texel(&e, &d, 0, 6, 1), RED, "between");
    assert_eq!(texel(&e, &d, 0, 1, 6), RED, "between");
    let (mut r, e, s, d) = pair(1);
    let b = Some([4, 4, 0, 8, 8, 1]);
    let (p, pitch, _) = s.app_lock(Some(&mut r), 0, b, 0).expect("lock");
    s.lock_dirty(0, 0, crate::d3d9::com::locked_region(&s, 0, b));
    let green = colour(16, GREEN);
    for y in 0..4 {
        // SAFETY: four rows of four texels from the rectangle's origin, inside the level.
        unsafe {
            std::ptr::copy_nonoverlapping(green.as_ptr(), p.add(y * pitch as usize), 16);
        }
    }
    s.unlock(&mut r, 0, None).expect("unlock");
    r.flush();
    update_texture(&mut r, &s, &d);
    assert_eq!(texel(&e, &d, 0, 6, 6), GREEN, "inside the lock");
    assert_eq!(texel(&e, &d, 0, 1, 1), RED, "outside the lock");
    let (mut r, e, s, d) = pair(2);
    s.add_dirty(0, Some([0, 0, 0, 4, 4, 1]));
    update_texture(&mut r, &s, &d);
    assert_eq!(texel(&e, &d, 0, 1, 1), BLUE, "l0 inside");
    assert_eq!(texel(&e, &d, 0, 6, 6), RED, "l0 outside");
    assert_eq!(texel(&e, &d, 1, 0, 0), BLUE, "l1 inside");
    assert_eq!(texel(&e, &d, 1, 3, 3), RED, "l1 outside");
    // a rectangle lock of level 1 makes nothing dirty (OL-5b (b), amended 13 Nov 2026 from
    // Windows run 20: the whole face stood here, the retained answer)
    s.lock_dirty(1, 0, Some([0, 0, 0, 1, 1, 1]));
    assert!(s.dirty_boxes(0).is_empty(), "level 1 rectangle");
}

/// OL-T5f (OL-5b, added 13 Nov 2026; amended 13 Nov 2026 from Windows run 24) without its
/// draw: a 64 x 64 system-memory source and a default-pool destination, red through a lock and
/// copied, then the whole source blue under D3DLOCK_NO_DIRTY_UPDATE; 32 and 65 single-texel
/// rectangles at (2i, 2j), each on a new pair: UpdateTexture makes every texel of the
/// destination blue; the source is then clean, so a second UpdateTexture after the source turns
/// green under D3DLOCK_NO_DIRTY_UPDATE changes nothing. The HRESULTs are OL-T5's
/// (dirty_regions_are_recorded).
#[test]
fn ol_t5f_from_32_rectangles_the_whole_texture_is_copied() {
    let nd = lock::NO_DIRTY_UPDATE;
    for n in [32u32, 65] {
        let (mut r, e) = recorder();
        let d = tex(&mut r, d3dfmt::X8R8G8B8, 64, 64, 1, pool::DEFAULT, 0);
        let s = tex(&mut r, d3dfmt::X8R8G8B8, 64, 64, 1, pool::SYSTEMMEM, 0);
        lock_rect_dirty(&s, &mut r, 0, 0, &colour(s.sub_bytes(0), RED));
        update_texture(&mut r, &s, &d);
        lock_rect_dirty(&s, &mut r, 0, nd, &colour(s.sub_bytes(0), BLUE));
        for i in 0..n {
            let (x, y) = (2 * (i % 32), 2 * (i / 32));
            s.add_dirty(0, Some([x, y, 0, x + 1, y + 1, 1]));
        }
        update_texture(&mut r, &s, &d);
        for y in 0..64 {
            for x in 0..64 {
                assert_eq!(texel(&e, &d, 0, x, y), BLUE, "n {n} ({x}, {y})");
            }
        }
        assert!(s.dirty_boxes(0).is_empty(), "n {n}: clean after the copy");
        lock_rect_dirty(&s, &mut r, 0, nd, &colour(s.sub_bytes(0), GREEN));
        update_texture(&mut r, &s, &d);
        assert_eq!(
            texel(&e, &d, 0, 63, 63),
            BLUE,
            "n {n}: a second UpdateTexture copies nothing"
        );
        assert_eq!(texel(&e, &d, 0, 0, 0), BLUE, "n {n}");
    }
}

/// OL-T5f's lock case (OL-5b, added 13 Nov 2026; retained, NEEDS-SOURCE) without its draw: on
/// OL-T5f's 64 x 64 pair, 31 single-texel rectangles at (2i, 0) added with AddDirtyRect and a
/// 32nd at (62, 0) made by a lock of level 0 with that rectangle and flags 0: every texel blue.
/// OL-5b's rule text gives the rest: 32 such rectangle locks alone reach the bound too, and a
/// rectangle lock of a lower level counts as none, so 31 rectangles and a level-1 rectangle lock
/// leave the texel between two rectangles red (fewer than 32 are kept apart, the retained answer
/// for 3 to 31).
#[test]
fn ol_t5f_a_level_0_rectangle_lock_counts_as_one_rectangle() {
    let nd = lock::NO_DIRTY_UPDATE;
    for (case, levels, adds, locks, lock_level) in [
        ("mixed", 1u32, 31u32, 1u32, 0u32),
        ("locks alone", 1, 0, 32, 0),
        ("lower level", 2, 31, 1, 1),
    ] {
        let (mut r, e) = recorder();
        let d = tex(&mut r, d3dfmt::X8R8G8B8, 64, 64, levels, pool::DEFAULT, 0);
        let s = tex(&mut r, d3dfmt::X8R8G8B8, 64, 64, levels, pool::SYSTEMMEM, 0);
        lock_rect_dirty(&s, &mut r, 0, 0, &colour(s.sub_bytes(0), RED));
        update_texture(&mut r, &s, &d);
        lock_rect_dirty(&s, &mut r, 0, nd, &colour(s.sub_bytes(0), BLUE));
        for i in 0..adds {
            s.add_dirty(0, Some([2 * i, 0, 0, 2 * i + 1, 1, 1]));
        }
        for i in adds..adds + locks {
            let (x, y) = (2 * (i % 32) as i32, 2 * (i / 32) as i32);
            let b = Some([x, y, 0, x + 1, y + 1, 1]);
            s.app_lock(Some(&mut r), lock_level, b, 0).expect("lock");
            s.lock_dirty(
                lock_level,
                0,
                crate::d3d9::com::locked_region(&s, lock_level, b),
            );
            s.unlock(&mut r, lock_level, None).expect("unlock");
        }
        r.flush();
        update_texture(&mut r, &s, &d);
        if lock_level == 0 {
            for y in 0..64 {
                for x in 0..64 {
                    assert_eq!(texel(&e, &d, 0, x, y), BLUE, "{case} ({x}, {y})");
                }
            }
        } else {
            assert_eq!(texel(&e, &d, 0, 0, 0), BLUE, "{case}: a rectangle");
            assert_eq!(
                texel(&e, &d, 0, 1, 0),
                RED,
                "{case}: between two rectangles"
            );
        }
    }
}

/// Application memory for a test (com.rs AppMem's shape): the bytes of a Vec the test keeps
/// and writes outside any lock.
#[derive(Debug)]
struct TestMem {
    ptr: std::ptr::NonNull<u8>,
    len: usize,
}

// SAFETY: a plain address of the test's Vec, which outlives the image.
unsafe impl Send for TestMem {}

impl vmmate_d3d9::cpustore::AppMemory for TestMem {
    fn bytes(&self) -> &[u8] {
        // SAFETY: the test's Vec of `len` bytes, alive for the image's life.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

/// OL-T5d (OL-5b (c), added 13 Nov 2026, LIC-O-9; amended 13 Nov 2026 from Windows run 20),
/// at the image level: a 16 x 16 X8R8G8B8 texture on application memory (what com.rs
/// app_memory makes under VMMATE_D3D9_COMPAT), filled red through a lock and copied; blue
/// written into the application's memory outside a lock; UpdateTexture: the destination is
/// still red (the first copy was blue, the retained answer); AddDirtyRect(NULL), UpdateTexture:
/// blue. Without the switch the texture keeps memory of its own (OM-6a) and the destination
/// stays red after both copies. A lock of level 0 makes such a texture dirty as a whole (the
/// retained answer of (c)'s lock route). The Direct3D 9Ex creation needs the executor (Mac).
#[test]
fn ol_t5d_a_source_on_application_memory_follows_the_dirty_region() {
    for adopted in [true, false] {
        let (mut r, e) = recorder();
        let d = tex(&mut r, d3dfmt::X8R8G8B8, 16, 16, 1, pool::DEFAULT, 0);
        let s = tex(&mut r, d3dfmt::X8R8G8B8, 16, 16, 1, pool::SYSTEMMEM, 0);
        let mut mem = vec![0u8; 16 * 16 * 4];
        let ptr = std::ptr::NonNull::new(mem.as_mut_ptr()).unwrap();
        if adopted {
            assert!(s.adopt(Box::new(TestMem {
                ptr,
                len: mem.len()
            })));
        }
        lock_rect_dirty(&s, &mut r, 0, 0, &colour(s.sub_bytes(0), RED));
        update_texture(&mut r, &s, &d);
        assert_eq!(texel(&e, &d, 0, 3, 3), RED, "adopted {adopted}");
        let blue = colour(mem.len(), BLUE);
        // SAFETY: the test's own buffer, which no lock holds now.
        unsafe { std::ptr::copy_nonoverlapping(blue.as_ptr(), ptr.as_ptr(), blue.len()) };
        update_texture(&mut r, &s, &d);
        assert_eq!(
            texel(&e, &d, 0, 3, 3),
            RED,
            "outside a lock, adopted {adopted}"
        );
        s.add_dirty(0, None);
        update_texture(&mut r, &s, &d);
        let want = if adopted { BLUE } else { RED };
        assert_eq!(
            texel(&e, &d, 0, 3, 3),
            want,
            "AddDirtyRect(NULL), adopted {adopted}"
        );
        s.lock_dirty(0, 0, Some([0, 0, 0, 1, 1, 1]));
        let whole = if adopted {
            [0, 0, 0, 16, 16, 1]
        } else {
            [0, 0, 0, 1, 1, 1]
        };
        assert_eq!(
            s.dirty_boxes(0),
            [whole],
            "a rectangle lock, adopted {adopted}"
        );
        drop(s);
        drop(mem);
    }
}
