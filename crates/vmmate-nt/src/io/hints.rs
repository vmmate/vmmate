// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Windows' caching hints of a plain file's open on its descriptor (engine patch arm64ec/0077;
//! `VMMATE_NT_ON=io_hints`, default off). Wine drops them on macOS (no `posix_fadvise`); server.c
//! calls [`vmm_io_hints`] as a descriptor enters the K2 cache (get_handle_fd, a pushed create_file
//! descriptor, a K4.3 local open):
//! - FILE_NO_INTERMEDIATE_BUFFERING: F_NOCACHE 1, aligned transfers bypass the unified buffer cache
//!   as Windows' unbuffered I/O does;
//! - FILE_RANDOM_ACCESS: F_RDAHEAD 0; FILE_SEQUENTIAL_ONLY: F_RDAHEAD 1 (random access wins).
//!
//! Both are per open file description, so they reach every duplicate of the descriptor and the
//! server's copy of that open; Windows keeps them per file object, the same
//! scope. Off by default: an unbuffered asset read then misses the cache on a warm relaunch, which
//! Windows also does but Wine and CrossOver do not, so the flip needs a cold and a warm launch A/B.

use crate::file::{FILE_IO_HINTS, vmm_nt_file_features};

pub const FILE_SEQUENTIAL_ONLY: u32 = 0x4;
pub const FILE_NO_INTERMEDIATE_BUFFERING: u32 = 0x8;
pub const FILE_RANDOM_ACCESS: u32 = 0x800;

/// What the options ask for: (F_NOCACHE on, F_RDAHEAD value or none).
pub fn hints(options: u32) -> (bool, Option<bool>) {
    let rdahead = if options & FILE_RANDOM_ACCESS != 0 {
        Some(false)
    } else if options & FILE_SEQUENTIAL_ONLY != 0 {
        Some(true)
    } else {
        None
    };
    (options & FILE_NO_INTERMEDIATE_BUFFERING != 0, rdahead)
}

/// server.c: `fd` of a handle opened with `options` enters the descriptor cache; `plain_file`:
/// its type is FD_TYPE_FILE.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_io_hints(fd: i32, plain_file: i32, options: u32) {
    let (nocache, rdahead) = hints(options);
    if plain_file == 0
        || (!nocache && rdahead.is_none())
        || vmm_nt_file_features() & FILE_IO_HINTS == 0
    {
        return;
    }
    apply(fd, nocache, rdahead);
}

#[cfg(target_os = "macos")]
fn apply(fd: i32, nocache: bool, rdahead: Option<bool>) {
    if nocache {
        // SAFETY: fcntl on a descriptor the caller owns; no memory is passed.
        unsafe { libc::fcntl(fd, libc::F_NOCACHE, 1) };
    }
    if let Some(on) = rdahead {
        // SAFETY: as above.
        unsafe { libc::fcntl(fd, libc::F_RDAHEAD, on as i32) };
    }
}

#[cfg(not(target_os = "macos"))]
fn apply(_fd: i32, _nocache: bool, _rdahead: Option<bool>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_to_hints() {
        assert_eq!(hints(0), (false, None));
        assert_eq!(hints(FILE_NO_INTERMEDIATE_BUFFERING), (true, None));
        assert_eq!(hints(FILE_SEQUENTIAL_ONLY), (false, Some(true)));
        assert_eq!(hints(FILE_RANDOM_ACCESS), (false, Some(false)));
        assert_eq!(
            hints(FILE_RANDOM_ACCESS | FILE_SEQUENTIAL_ONLY | FILE_NO_INTERMEDIATE_BUFFERING),
            (true, Some(false))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn applies_on_a_real_descriptor() {
        let path = std::env::temp_dir().join(format!("vmm-hints-{}", std::process::id()));
        let f = std::fs::File::create(&path).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
        apply(fd, true, Some(false));
        // F_NOCACHE has no getter; F_RDAHEAD neither: the calls must at least leave the fd usable
        // SAFETY: a valid descriptor.
        assert!(unsafe { libc::fcntl(fd, libc::F_GETFL) } >= 0);
        drop(f);
        let _ = std::fs::remove_file(path);
    }
}
