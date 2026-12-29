//! Tier-1 local regions form only in mapped PE images (`Config::region_max`,
//! docs/designs/x86-region-tier1.md 2.1): the same loop forms a region
//! inside an image (at its own base or rebased) and stays the switch-off block, word for word,
//! in anonymous memory, where the refusal is counted (`REGION_OFF_IMAGE`); an image that goes
//! away (its range invalidated) stops counting, one mapped there again counts again, and a change
//! inside an image (not its header) keeps it. In an image, only a loop head forms one. x64 on
//! every host; i386 where the window below 4 GiB can be mapped, on macOS in the signed runner.

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{self, Config, Jit};
use vmmate_x86::testkit;

/// A loop with an if/else, the same bytes in x64 and i386:
/// `1: mov %ecx,%eax; and $3,%eax; cmp $1,%eax; jne 3f; add $5,%edx; jmp 2f;
///  3: sub $1,%edx; 2: dec %ecx; jnz 1b; ret`
const LOOP: [u8; 23] = [
    0x89, 0xc8, 0x83, 0xe0, 0x03, 0x83, 0xf8, 0x01, 0x75, 0x05, 0x83, 0xc2, 0x05, 0xeb, 0x03, 0x83,
    0xea, 0x01, 0xff, 0xc9, 0x75, 0xea, 0xc3,
];
/// The loop's body without its back edge, the same bytes in x64 and i386 (an if/else that
/// falls into a RET): forks into a path, but nothing comes back to the entry.
/// `mov %ecx,%eax; and $3,%eax; cmp $1,%eax; jne 3f; add $5,%edx; jmp 2f;
///  3: sub $1,%edx; 2: dec %ecx; ret`
const STRAIGHT: [u8; 21] = [
    0x89, 0xc8, 0x83, 0xe0, 0x03, 0x83, 0xf8, 0x01, 0x75, 0x05, 0x83, 0xc2, 0x05, 0xeb, 0x03, 0x83,
    0xea, 0x01, 0xff, 0xc9, 0xc3,
];
const SIZE: u64 = 0x20000;
const CODE: u64 = 0x1000;

/// The levers forced on every Jit (the gate's passes) change what forms: skip there.
fn forced() -> bool {
    std::env::var_os("VMMATE_X86_LEVERS_FORCE").is_some()
        || std::env::var_os("VMMATE_X86_TIER2_FORCE").is_some()
}

fn put(at: u64, b: &[u8]) {
    // SAFETY: inside a read-write mapping of this test's own.
    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), at as *mut u8, b.len()) };
}

/// A fresh read-write anonymous mapping of [`SIZE`] bytes at a 64 KiB boundary, leaked (the
/// JIT's memos keep its addresses).
fn anon() -> u64 {
    // SAFETY: a fresh anonymous mapping (no MAP_FIXED).
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (SIZE + 0x10000) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    (p as u64 + 0xffff) & !0xffff
}

/// [`SIZE`] bytes at the first free 64 KiB-aligned address from `from` below 4 GiB.
fn low(from: u64) -> u64 {
    (0..256)
        .map(|k| from + k * 0x40_0000)
        .find_map(|at| testkit::map_fixed(at, SIZE as usize))
        .expect("a free range below 4 GiB")
}

/// A minimal PE header at `base` (64 KiB-aligned) for an image of [`SIZE`] bytes linked at
/// `image_base` (rebased when it differs from `base`).
fn header(base: u64, pe32: bool, image_base: u64) {
    let mut h = vec![0u8; 0x400];
    h[..2].copy_from_slice(b"MZ");
    h[60..64].copy_from_slice(&0x80u32.to_le_bytes());
    h[0x80..0x84].copy_from_slice(b"PE\0\0");
    let (machine, optsz, magic) = if pe32 {
        (0x14cu16, 0xe0u16, 0x10bu16)
    } else {
        (0x8664, 0xf0, 0x20b)
    };
    h[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
    h[0x88..0x8c].copy_from_slice(&0x5eed_0001u32.to_le_bytes());
    h[0x94..0x96].copy_from_slice(&optsz.to_le_bytes());
    let opt = 0x98;
    h[opt..opt + 2].copy_from_slice(&magic.to_le_bytes());
    if pe32 {
        h[opt + 28..opt + 32].copy_from_slice(&(image_base as u32).to_le_bytes());
    } else {
        h[opt + 24..opt + 32].copy_from_slice(&image_base.to_le_bytes());
    }
    h[opt + 56..opt + 60].copy_from_slice(&(SIZE as u32).to_le_bytes());
    h[opt + 60..opt + 64].copy_from_slice(&0x400u32.to_le_bytes());
    put(base, &h);
}

fn on(bits32: bool) -> Jit {
    Jit::new(Config {
        region_max: jit::REGION_DEFAULT,
        bits32,
        ..Config::default()
    })
}

fn off(bits32: bool) -> Jit {
    Jit::new(Config {
        region_max: 0,
        bits32,
        ..Config::default()
    })
}

/// The code words with host addresses particular to each Jit (MOVZ/MOVK immediates) masked.
fn mask(v: Vec<u32>) -> Vec<u32> {
    v.into_iter()
        .map(|w| match w & 0x7f80_0000 {
            0x5280_0000 | 0x7280_0000 => w & !(0xffff << 5),
            _ => w,
        })
        .collect()
}

fn region_at(j: &mut Jit, at: u64) -> bool {
    jit::test_translate_code(j, at)
        .unwrap_or_else(|| panic!("{at:#x}: no translation"))
        .1
}

/// The loop in an image at `img` and in anonymous memory at `anon`: a region in the image
/// only; in anonymous memory the refusal is counted and the code is the switch-off block's.
fn image_only(what: &str, img: u64, anon: u64, bits32: bool) {
    header(img, bits32, img);
    put(img + CODE, &LOOP);
    put(anon + CODE, &LOOP);
    let (mut on, mut off) = (on(bits32), off(bits32));
    assert!(
        region_at(&mut on, img + CODE),
        "{what}: no region in the image"
    );
    let r0 = jit::REGION_OFF_IMAGE.load(Ordering::Relaxed);
    let (a, ra) = jit::test_translate_code(&mut on, anon + CODE).expect("anonymous");
    assert!(!ra, "{what}: a region in anonymous memory");
    assert!(
        jit::REGION_OFF_IMAGE.load(Ordering::Relaxed) > r0,
        "{what}: the refusal is not counted"
    );
    let (b, _) = jit::test_translate_code(&mut off, anon + CODE).expect("anonymous, off");
    assert_eq!(
        mask(a),
        mask(b),
        "{what}: anonymous code differs from the switch-off block"
    );
    // switch off: no region in the image, no refusal counted
    let r1 = jit::REGION_OFF_IMAGE.load(Ordering::Relaxed);
    assert!(
        !region_at(&mut off, img + CODE),
        "{what}: a region with the switch off"
    );
    assert!(!region_at(&mut off, anon + CODE));
    assert_eq!(
        jit::REGION_OFF_IMAGE.load(Ordering::Relaxed),
        r1,
        "{what}: a refusal counted with the switch off"
    );
}

/// In an image, an entry that no branch comes back to (if/else code into a RET) forms no region:
/// the refusal is counted and the code is the switch-off block's, word for word; the loop at
/// another entry of the same image still forms one.
fn loop_heads_only(what: &str, img: u64, bits32: bool) {
    header(img, bits32, img);
    put(img + CODE, &LOOP);
    put(img + CODE + 0x100, &STRAIGHT);
    let (mut on, mut off) = (on(bits32), off(bits32));
    let n0 = jit::REGION_NO_LOOP.load(Ordering::Relaxed);
    let (a, ra) = jit::test_translate_code(&mut on, img + CODE + 0x100).expect("straight");
    assert!(!ra, "{what}: a region at an entry no branch comes back to");
    assert!(
        jit::REGION_NO_LOOP.load(Ordering::Relaxed) > n0,
        "{what}: the refusal is not counted"
    );
    let (b, _) = jit::test_translate_code(&mut off, img + CODE + 0x100).expect("straight, off");
    assert_eq!(
        mask(a),
        mask(b),
        "{what}: the code differs from the switch-off block"
    );
    assert!(
        region_at(&mut on, img + CODE),
        "{what}: no region at the loop head"
    );
}

/// An image linked elsewhere (rebased) forms regions; once its range is invalidated with the
/// header gone (unloaded, anonymous memory there) it does not; mapped again, it does.
fn rebased_and_unloaded(what: &str, img: u64, bits32: bool) {
    let linked = if bits32 { 0x1000_0000 } else { 0x1_4000_0000 };
    assert_ne!(img, linked);
    header(img, bits32, linked);
    put(img + CODE, &LOOP);
    let mut j = on(bits32);
    assert!(
        region_at(&mut j, img + CODE),
        "{what}: no region in a rebased image"
    );
    // a write or protection change inside the image (not its header page) keeps it: the header
    // is gone here, and the memo still holds the image
    put(img, &[0u8; 0x400]);
    j.invalidate(img + CODE, 0x1000);
    assert!(
        region_at(&mut j, img + CODE),
        "{what}: an image forgotten by a change inside it"
    );
    j.invalidate(img, SIZE);
    assert!(
        !region_at(&mut j, img + CODE),
        "{what}: a region after the image went away"
    );
    header(img, bits32, img);
    j.invalidate(img, SIZE);
    assert!(
        region_at(&mut j, img + CODE),
        "{what}: no region in the image mapped again"
    );
}

#[test]
fn x64_regions_form_in_images_only() {
    if forced() {
        return;
    }
    let _g = testkit::lock();
    image_only("x64", anon(), anon(), false);
}

#[test]
fn x64_regions_form_at_loop_heads_only() {
    if forced() {
        return;
    }
    let _g = testkit::lock();
    loop_heads_only("x64", anon(), false);
}

#[test]
fn x64_rebased_and_unloaded_images() {
    if forced() {
        return;
    }
    let _g = testkit::lock();
    rebased_and_unloaded("x64", anon(), false);
}

#[test]
fn i386_regions_form_in_images_only() {
    if testkit::skip_i386() || forced() {
        return;
    }
    let _g = testkit::lock();
    image_only("i386", low(0x6000_0000), low(0x5000_0000), true);
}

#[test]
fn i386_regions_form_at_loop_heads_only() {
    if testkit::skip_i386() || forced() {
        return;
    }
    let _g = testkit::lock();
    loop_heads_only("i386", low(0x7000_0000), true);
}

#[test]
fn i386_rebased_and_unloaded_images() {
    if testkit::skip_i386() || forced() {
        return;
    }
    let _g = testkit::lock();
    rebased_and_unloaded("i386", low(0x6800_0000), true);
}

/// With tier 2 on, a loop head tier 2 can take forms no region (its back edges stay slots for
/// it), and one it refuses keeps its region: here its first instruction writes AH, which tier 2
/// does not lower (with tier 2 on everywhere, every head lost its region).
#[test]
fn x64_regions_stay_at_heads_tier2_refuses() {
    if forced() {
        return;
    }
    let _g = testkit::lock();
    jit::smc::enable();
    jit::fault::install_guest_faults();
    let img = anon();
    header(img, false, img);
    put(img + CODE, &LOOP);
    let mut ah = vec![0x88, 0xc4];
    ah.extend_from_slice(&LOOP);
    ah[23] = 0xe8;
    put(img + CODE + 0x100, &ah);
    let j = jit::SharedJit::new(Config {
        region_max: jit::REGION_DEFAULT,
        tier2: 1,
        tso: jit::Tso::None,
        ..Config::default()
    });
    let mut g = j.lock();
    assert!(
        !region_at(&mut g, img + CODE),
        "a head tier 2 takes forms no region"
    );
    assert!(
        region_at(&mut g, img + CODE + 0x100),
        "a head tier 2 refuses keeps its region"
    );
}
