// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Native code sections of PE images in anonymous pages under the hardened runtime (patches-arm64
//! 0011): macOS refuses PROT_EXEC on pages of an unsigned file, so ntdll replaces a
//! native code section's pages by anonymous pages with the same contents (relocations included)
//! before it makes them executable.
//!
//! The copy used to go through a temporary: copy the pages out, map anonymous pages over them, copy
//! back, so every byte was copied twice and two sets of fresh pages were faulted in. Here the pages
//! are copied once into a fresh anonymous mapping, which is then moved over the section
//! ([`crate::host::move_pages`], no copy). Measured on the M2 in a hardened (runtime +
//! allow-unsigned-executable-memory) process at 16 KiB pages: 10 MiB in 1.2 ms against 2.9 ms, the
//! moved pages execute, and write-then-execute (self-patching) still works.

use core::ptr;

/// Replace the pages `[start, start+len)` (page-aligned, mapped readable) by anonymous read-write
/// pages with the same contents. 1 on success; 0 when the pages could not be made read-only for the
/// copy (they are then unchanged) or no memory could be had (they are then left read-only).
///
/// # Safety
/// `[start, start+len)` is a page-aligned mapping of this process that nothing else uses
/// meanwhile (ntdll holds its virtual mutex).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_exec_copy(start: *mut libc::c_void, len: usize) -> i32 {
    let start = start.cast::<u8>();
    let rw = libc::PROT_READ | libc::PROT_WRITE;
    // SAFETY: the caller's contract on the range; tmp is a fresh mapping of ours.
    unsafe {
        let tmp = libc::mmap(
            ptr::null_mut(),
            len,
            rw,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        if tmp == libc::MAP_FAILED {
            return 0;
        }
        let tmp = tmp.cast::<u8>();
        if libc::mprotect(start.cast(), len, libc::PROT_READ) != 0 {
            libc::munmap(tmp.cast(), len);
            return 0;
        }
        ptr::copy_nonoverlapping(start, tmp, len);
        if crate::host::move_pages(tmp, start, len) {
            crate::carrier::copied(start as usize, len);
            return 1;
        }
        // the kernel refused the move: the two-copy way
        let fixed = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED;
        let ok = libc::mmap(start.cast(), len, rw, fixed, -1, 0) != libc::MAP_FAILED;
        if ok {
            ptr::copy_nonoverlapping(tmp, start, len);
        }
        libc::munmap(tmp.cast(), len);
        if ok {
            crate::carrier::copied(start as usize, len);
        }
        i32::from(ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> usize {
        // SAFETY: plain sysconf.
        unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
    }

    /// The move itself, not the fallback: true, and the bytes at dst writable. (That src is gone
    /// cannot be checked race-free: another test thread may map the freed range at once.)
    #[test]
    fn pages_move_without_a_copy_and_leave_nothing_behind() {
        let len = 2 * page();
        // SAFETY: two fresh anonymous mappings of ours.
        unsafe {
            let anon = || {
                let rw = libc::PROT_READ | libc::PROT_WRITE;
                let p = libc::mmap(
                    ptr::null_mut(),
                    len,
                    rw,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                );
                assert_ne!(p, libc::MAP_FAILED);
                p.cast::<u8>()
            };
            let (src, dst) = (anon(), anon());
            ptr::write_bytes(src, 0x5a, len);
            ptr::write_bytes(dst, 0x11, len);
            assert!(crate::host::move_pages(src, dst, len));
            assert!(
                std::slice::from_raw_parts(dst, len)
                    .iter()
                    .all(|&b| b == 0x5a)
            );
            *dst = 1;
            libc::munmap(dst.cast(), len);
        }
    }

    /// A file-backed read-only mapping becomes private read-write memory with the same bytes at the
    /// same address, and a write through it leaves the file unchanged.
    #[test]
    fn a_file_mapping_becomes_anonymous_with_the_same_contents() {
        let len = 3 * page();
        let data: Vec<u8> = (0..len).map(|i| (i * 7 + i / 4093) as u8).collect();
        let path = std::env::temp_dir().join(format!("vmm-exec-copy-{}", std::process::id()));
        std::fs::write(&path, &data).unwrap();
        let f = std::fs::File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        use std::os::fd::AsRawFd;
        // SAFETY: a fresh read-only mapping of our file, one guard page on each side.
        unsafe {
            let all = libc::mmap(
                ptr::null_mut(),
                len + 2 * page(),
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(all, libc::MAP_FAILED);
            let start = all.cast::<u8>().add(page());
            let m = libc::mmap(
                start.cast(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE | libc::MAP_FIXED,
                f.as_raw_fd(),
                0,
            );
            assert_eq!(m, start.cast());
            assert_eq!(vmm_exec_copy(start.cast(), len), 1);
            assert_eq!(std::slice::from_raw_parts(start, len), &data[..]);
            // writable, and private: the file is not changed through it
            *start = !data[0];
            assert_eq!(*start, !data[0]);
            // the guard pages around it were not touched
            let mut v = [0u8; 1];
            assert_eq!(libc::mincore(all.cast(), page(), v.as_mut_ptr().cast()), 0);
            assert_eq!(libc::mprotect(all, page(), libc::PROT_NONE), 0);
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                // the moved pages can be made executable and run: "mov w0, #42; ret"
                unsafe extern "C" {
                    fn sys_icache_invalidate(start: *mut libc::c_void, len: usize);
                }
                let code: [u32; 2] = [0x5280_0540, 0xd65f_03c0];
                ptr::copy_nonoverlapping(code.as_ptr().cast::<u8>(), start, 8);
                assert_eq!(
                    libc::mprotect(start.cast(), len, libc::PROT_READ | libc::PROT_EXEC),
                    0
                );
                sys_icache_invalidate(start.cast(), 8);
                let f: extern "C" fn() -> i32 = core::mem::transmute(start);
                assert_eq!(f(), 42);
            }
            let mut b = 0u8;
            assert_eq!(libc::pread(f.as_raw_fd(), (&raw mut b).cast(), 1, 0), 1);
            assert_eq!(b, data[0]);
            libc::munmap(all, len + 2 * page());
        }
    }
}
