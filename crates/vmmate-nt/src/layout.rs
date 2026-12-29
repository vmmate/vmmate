// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K7e: where the low layout ends (docs/designs/k7e-two-stage-loader.md).
//!
//! On entitled native arm64 engines ntdll gives the process Windows' low address space by
//! replacing the loader's `__PAGEZERO` (patches-arm64/0006, the low layout). The stage-1 loader
//! (`wine.app`) has a 4 GB page zero and sits at 4 GB + its ASLR slide, so the low layout ends at
//! 4 GB. The stage-2 loader (`wine-low.app`, entered with `VMMATE_NT_ON=low_image`) has a page
//! zero past 4 GB (8 GB) with its segments above it: the low layout may then take everything
//! below the loader's lowest segment, so programs linked at 0x1_0000_0000 without relocations
//! (64-bit Free Pascal / Lazarus: PeaZip) map at their base.
//!
//! [`low_end`] reads the main image's load commands (pure, bounds-checked, tested);
//! [`vmm_nt_low_end`] is ntdll's entry. Anything unexpected gives 4 GB, today's layout.

/// The end of the low layout under a 4 GB page zero (and the answer for anything unexpected).
pub const LOW_4G: u64 = 0x1_0000_0000;

/// The opt-in name in `VMMATE_NT_ON` that the stage-1 loader reads (C glue in `loader/main.c`:
/// it runs before ntdll.so, and so before this crate, is loaded).
pub const SWITCH: &[u8] = b"low_image";

const MH_MAGIC_64: u32 = 0xfeed_facf;
const LC_SEGMENT_64: u32 = 0x19;
const HEADER_64: usize = 32;
const SEGMENT_64: usize = 72;
/// Larger load-command areas are not a loader's: give up (4 GB).
pub const CMDS_MAX: usize = 0x8000;
const PAGE: u64 = 0x4000;

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    let s = b.get(off..off.checked_add(8)?)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(u64::from_le_bytes(a))
}

/// The end of the low layout for a main image whose mach header and load commands are `image`
/// (at least `32 + sizeofcmds` bytes) and whose header is mapped at `loaded`.
///
/// - Page zero (`__PAGEZERO`, at vmaddr 0) of 4 GB or less, or no page zero: 4 GB.
/// - Larger: the lowest other segment's mapped address (link address + slide, where the slide is
///   `loaded` - `__TEXT`'s link address), rounded down to 16 KiB, and at least 4 GB.
/// - Malformed or unexpected (not a 64-bit header, truncated commands, no `__TEXT`, a segment
///   below page zero's end, overflow): 4 GB.
pub fn low_end(image: &[u8], loaded: u64) -> u64 {
    parse(image, loaded).unwrap_or(LOW_4G)
}

fn parse(image: &[u8], loaded: u64) -> Option<u64> {
    if u32_at(image, 0)? != MH_MAGIC_64 {
        return None;
    }
    let ncmds = u32_at(image, 16)? as usize;
    let sizeofcmds = u32_at(image, 20)? as usize;
    if sizeofcmds > CMDS_MAX {
        return None;
    }
    let cmds = image.get(HEADER_64..HEADER_64.checked_add(sizeofcmds)?)?;
    let mut zero_end: Option<u64> = None;
    let mut text: Option<u64> = None;
    let mut lowest: Option<u64> = None;
    let mut off = 0usize;
    for _ in 0..ncmds {
        let cmd = u32_at(cmds, off)?;
        let size = u32_at(cmds, off + 4)? as usize;
        if size < 8 || off.checked_add(size)? > cmds.len() {
            return None;
        }
        if cmd == LC_SEGMENT_64 {
            if size < SEGMENT_64 {
                return None;
            }
            let name = &cmds[off + 8..off + 24];
            let vmaddr = u64_at(cmds, off + 24)?;
            let vmsize = u64_at(cmds, off + 32)?;
            if name.starts_with(b"__PAGEZERO\0") {
                if vmaddr != 0 {
                    return None;
                }
                zero_end = Some(vmsize);
            } else if vmsize != 0 {
                if name.starts_with(b"__TEXT\0") {
                    text = Some(vmaddr);
                }
                lowest = Some(lowest.map_or(vmaddr, |l: u64| l.min(vmaddr)));
            }
        }
        off += size;
    }
    let zero_end = zero_end.unwrap_or(0);
    if zero_end <= LOW_4G {
        return Some(LOW_4G);
    }
    let (text, lowest) = (text?, lowest?);
    if lowest < zero_end {
        return None;
    }
    let slide = loaded.checked_sub(text)?;
    let end = lowest.checked_add(slide)? & !(PAGE - 1);
    Some(end.max(LOW_4G))
}

/// The guard before ntdll unmaps `[0x10000, end)`: the host region holding 4 GB must be the
/// page-zero entry itself (`[start, stop)`, maximum protection none) and reach `end`, so that the
/// unmap can only remove page zero (never the dyld shared cache or anything dyld mapped).
/// `region` is mach_vm_region's answer for 4 GB (None: the call failed). Gives `end` or 4 GB.
pub fn guarded(end: u64, region: Option<(u64, u64, i32)>) -> u64 {
    if end <= LOW_4G {
        return LOW_4G;
    }
    match region {
        Some((start, stop, max_prot)) if start <= LOW_4G && stop >= end && max_prot == 0 => end,
        _ => LOW_4G,
    }
}

#[cfg(target_os = "macos")]
mod host {
    /// `vm_region_basic_info_data_64_t`.
    #[repr(C, packed(4))]
    #[derive(Default)]
    pub struct BasicInfo64 {
        pub protection: i32,
        pub max_protection: i32,
        pub inheritance: u32,
        pub shared: u32,
        pub reserved: u32,
        pub offset: u64,
        pub behavior: i32,
        pub user_wired_count: u16,
    }
    pub const VM_REGION_BASIC_INFO_64: i32 = 9;
    unsafe extern "C" {
        pub static mach_task_self_: u32;
        pub fn _dyld_get_image_header(index: u32) -> *const u8;
        pub fn mach_vm_region(
            task: u32,
            address: *mut u64,
            size: *mut u64,
            flavor: i32,
            info: *mut BasicInfo64,
            count: *mut u32,
            object_name: *mut u32,
        ) -> i32;
        pub fn mach_port_deallocate(task: u32, name: u32) -> i32;
    }

    /// The host region at or above `addr`: (start, end, maximum protection).
    pub fn region(addr: u64) -> Option<(u64, u64, i32)> {
        let (mut a, mut size, mut obj) = (addr, 0u64, 0u32);
        let mut info = BasicInfo64::default();
        let mut count = (core::mem::size_of::<BasicInfo64>() / 4) as u32;
        // SAFETY: a query of our own task into locals.
        let kr = unsafe {
            mach_vm_region(
                mach_task_self_,
                &mut a,
                &mut size,
                VM_REGION_BASIC_INFO_64,
                &mut info,
                &mut count,
                &mut obj,
            )
        };
        if obj != 0 {
            // SAFETY: releasing the name right the call handed us.
            unsafe { mach_port_deallocate(mach_task_self_, obj) };
        }
        let max = info.max_protection;
        (kr == 0).then(|| (a, a.saturating_add(size), max))
    }
}

/// ntdll's entry (the low-layout probe, after its MAP_FIXED page at 0x10000 and before it unmaps
/// page zero): where the low layout ends for this process's loader. Reads the main image's own
/// mapped header (dyld's image 0 is the main executable), then checks that page zero really
/// covers 4 GB .. end ([`guarded`]).
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_low_end() -> u64 {
    // SAFETY: dyld returns the main executable's mapped mach header (readable for as long as the
    // process runs); only 32 bytes are read before sizeofcmds is known and capped at CMDS_MAX,
    // and a mapped image's load commands follow its header within its __TEXT segment.
    let end = unsafe {
        let hdr = host::_dyld_get_image_header(0);
        if hdr.is_null() {
            return LOW_4G;
        }
        let head = core::slice::from_raw_parts(hdr, HEADER_64);
        let Some(sizeofcmds) = u32_at(head, 20) else {
            return LOW_4G;
        };
        let n = sizeofcmds as usize;
        if n > CMDS_MAX {
            return LOW_4G;
        }
        low_end(core::slice::from_raw_parts(hdr, HEADER_64 + n), hdr as u64)
    };
    if end <= LOW_4G {
        return LOW_4G;
    }
    guarded(end, host::region(LOW_4G))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(name: &str, vmaddr: u64, vmsize: u64) -> Vec<u8> {
        let mut c = vec![0u8; SEGMENT_64];
        c[0..4].copy_from_slice(&LC_SEGMENT_64.to_le_bytes());
        c[4..8].copy_from_slice(&(SEGMENT_64 as u32).to_le_bytes());
        c[8..8 + name.len()].copy_from_slice(name.as_bytes());
        c[24..32].copy_from_slice(&vmaddr.to_le_bytes());
        c[32..40].copy_from_slice(&vmsize.to_le_bytes());
        c
    }

    fn other(cmd: u32, size: usize) -> Vec<u8> {
        let mut c = vec![0u8; size];
        c[0..4].copy_from_slice(&cmd.to_le_bytes());
        c[4..8].copy_from_slice(&(size as u32).to_le_bytes());
        c
    }

    fn image(cmds: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = cmds.concat();
        let mut h = vec![0u8; HEADER_64];
        h[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        h[16..20].copy_from_slice(&(cmds.len() as u32).to_le_bytes());
        h[20..24].copy_from_slice(&(body.len() as u32).to_le_bytes());
        h.extend(body);
        h
    }

    /// Today's stage-1 loader (ref1's wine.app): page zero 4 GB, __TEXT at 4 GB, the 4 GB
    /// WINE_RESERVE after its data.
    fn stage1() -> Vec<u8> {
        image(&[
            seg("__PAGEZERO", 0, 0x1_0000_0000),
            seg("__TEXT", 0x1_0000_0000, 0x4000),
            seg("__DATA_CONST", 0x1_0000_4000, 0x4000),
            seg("__DATA", 0x1_0000_8000, 0x4000),
            seg("WINE_RESERVE", 0x1_0000_c000, 0xff00_0000),
            other(0x32, 32),
            seg("__LINKEDIT", 0x1_ff00_c000, 0x8000),
        ])
    }

    /// The stage-2 loader (wine-low.app): every segment 4 GB higher, page zero 8 GB.
    fn stage2() -> Vec<u8> {
        image(&[
            seg("__PAGEZERO", 0, 0x2_0000_0000),
            seg("__TEXT", 0x2_0000_0000, 0x4000),
            seg("__DATA_CONST", 0x2_0000_4000, 0x4000),
            seg("__DATA", 0x2_0000_8000, 0x4000),
            seg("WINE_RESERVE", 0x2_0000_c000, 0xff00_0000),
            other(0x32, 32),
            seg("__LINKEDIT", 0x2_ff00_c000, 0x8000),
        ])
    }

    #[test]
    fn stage1_keeps_4g() {
        assert_eq!(low_end(&stage1(), 0x1_0030_2000), LOW_4G);
        assert_eq!(low_end(&stage1(), 0x1_0000_0000), LOW_4G);
    }

    #[test]
    fn stage2_takes_up_to_the_slid_loader() {
        assert_eq!(low_end(&stage2(), 0x2_0279_8000), 0x2_0279_8000);
        assert_eq!(low_end(&stage2(), 0x2_0000_0000), 0x2_0000_0000);
        // a slide that is not 16 KiB aligned rounds down
        assert_eq!(low_end(&stage2(), 0x2_0000_5000), 0x2_0000_4000);
    }

    #[test]
    fn lowest_segment_counts_not_text() {
        // a data segment linked below __TEXT (and above page zero) bounds the layout
        let img = image(&[
            seg("__PAGEZERO", 0, 0x2_0000_0000),
            seg("__TEXT", 0x2_1000_0000, 0x4000),
            seg("__DATA", 0x2_0800_0000, 0x4000),
        ]);
        assert_eq!(low_end(&img, 0x2_1000_0000 + 0x10_0000), 0x2_0810_0000);
    }

    #[test]
    fn malformed_gives_4g() {
        let good = stage2();
        // truncated anywhere
        for n in [0, 4, 31, 32, 40, 100, good.len() - 1] {
            assert_eq!(low_end(&good[..n], 0x2_0000_0000), LOW_4G, "len {n}");
        }
        // wrong magic (32-bit header)
        let mut b = good.clone();
        b[0..4].copy_from_slice(&0xfeed_faceu32.to_le_bytes());
        assert_eq!(low_end(&b, 0x2_0000_0000), LOW_4G);
        // sizeofcmds too large
        let mut b = good.clone();
        b[20..24].copy_from_slice(&((CMDS_MAX + 1) as u32).to_le_bytes());
        assert_eq!(low_end(&b, 0x2_0000_0000), LOW_4G);
        // a command claiming more than the area, and one claiming 0 bytes
        let mut b = good.clone();
        b[HEADER_64 + 4..HEADER_64 + 8].copy_from_slice(&0x1000u32.to_le_bytes());
        assert_eq!(low_end(&b, 0x2_0000_0000), LOW_4G);
        let mut b = good.clone();
        b[HEADER_64 + 4..HEADER_64 + 8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(low_end(&b, 0x2_0000_0000), LOW_4G);
        // loaded below the link address (negative slide)
        assert_eq!(low_end(&good, 0x1_f000_0000), LOW_4G);
    }

    #[test]
    fn odd_layouts_give_4g() {
        // page zero not at 0
        let img = image(&[
            seg("__PAGEZERO", 0x1000, 0x2_0000_0000),
            seg("__TEXT", 0x2_0000_1000, 0x4000),
        ]);
        assert_eq!(low_end(&img, 0x2_0000_1000), LOW_4G);
        // a segment inside page zero
        let img = image(&[
            seg("__PAGEZERO", 0, 0x2_0000_0000),
            seg("__TEXT", 0x2_0000_0000, 0x4000),
            seg("__DATA", 0x1_8000_0000, 0x4000),
        ]);
        assert_eq!(low_end(&img, 0x2_0000_0000), LOW_4G);
        // no __TEXT
        let img = image(&[
            seg("__PAGEZERO", 0, 0x2_0000_0000),
            seg("__DATA", 0x2_0000_0000, 0x4000),
        ]);
        assert_eq!(low_end(&img, 0x2_0000_0000), LOW_4G);
        // no page zero at all
        let img = image(&[seg("__TEXT", 0x1_0000_0000, 0x4000)]);
        assert_eq!(low_end(&img, 0x1_0000_0000), LOW_4G);
        // a similarly named segment is not page zero
        let img = image(&[
            seg("__PAGEZEROX", 0, 0x2_0000_0000),
            seg("__TEXT", 0x2_0000_0000, 0x4000),
        ]);
        assert_eq!(low_end(&img, 0x2_0000_0000), LOW_4G);
    }

    #[test]
    fn guard_only_page_zero() {
        let end = 0x2_02cb_8000;
        // measured: the entitled page-zero entry after the probe's page at 0x10000
        assert_eq!(guarded(end, Some((0x14000, end, 0))), end);
        assert_eq!(guarded(end, Some((0x14000, end + 0x4000, 0))), end);
        // something else at or above 4 GB (the shared cache, a dyld mapping): keep 4 GB
        assert_eq!(
            guarded(end, Some((0x1_8000_0000, 0x3_0000_0000, 5))),
            LOW_4G
        );
        assert_eq!(guarded(end, Some((0x14000, end - 0x4000, 0))), LOW_4G);
        assert_eq!(guarded(end, Some((0x14000, end, 1))), LOW_4G);
        assert_eq!(guarded(end, None), LOW_4G);
        // stage 1 never asks
        assert_eq!(guarded(LOW_4G, Some((0x14000, end, 0))), LOW_4G);
    }

    #[test]
    fn switch_name() {
        assert_eq!(SWITCH, b"low_image");
    }
}
